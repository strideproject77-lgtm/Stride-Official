//! OpenSL ES (Android flavour) object graph for native games: engine, output mix and audio players
//! fed through an Android simple buffer queue with PCM data.
//!
//! Real behaviour: objects/interfaces live in guest memory as the `(*itf)->Method(itf, ...)` vtables
//! the NDK headers define; every method slot is a guest SVC thunk handled here. PCM buffers
//! (8/16-bit, mono/stereo) are converted and queued to `audio_out`, and the buffer-queue callback is
//! invoked in guest context after a buffer has been consumed (see `take_ready_work`).
//!
//! Not implemented (fails closed with SL_RESULT_FEATURE_UNSUPPORTED / CONTENT_UNSUPPORTED): URI and
//! asset-fd (compressed) sources, recorders, MIDI, 3D, effects, play-position events (callbacks
//! for markers/head-at-end are stored but never fired). Nothing here proves audible output.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, GuestMemory};
use crate::libc_extra::{err, Ret};
use crate::libc_shim::SharedLibcState;

const P: T = T::Pointer;
const U32: T = T::U32;

pub const SL_RESULT_SUCCESS: u64 = 0;
pub const SL_RESULT_PRECONDITIONS_VIOLATED: u64 = 1;
pub const SL_RESULT_PARAMETER_INVALID: u64 = 2;
pub const SL_RESULT_MEMORY_FAILURE: u64 = 3;
pub const SL_RESULT_BUFFER_INSUFFICIENT: u64 = 7;
pub const SL_RESULT_CONTENT_UNSUPPORTED: u64 = 9;
pub const SL_RESULT_FEATURE_UNSUPPORTED: u64 = 12;

const LOCATOR_OUTPUTMIX: u32 = 4;
const LOCATOR_BUFFERQUEUE: u32 = 6;
const LOCATOR_ANDROID_BQ: u32 = 0x8000_07BD;
const FORMAT_PCM: u32 = 2;
const MAX_QUEUE_BUFFERS: u32 = 64;
const FRAMES_AHEAD: usize = 4096;
const MAX_BUFFERS_PER_SERVICE: usize = 8;

/// Names that can be requested through `SL_IID_*` (tags match libc_data's identity structures).
pub const IID_NAMES: [&str; 7] = [
    "SL_IID_ENGINE", "SL_IID_PLAY", "SL_IID_RECORD", "SL_IID_VOLUME", "SL_IID_ANDROIDSIMPLEBUFFERQUEUE",
    "SL_IID_BUFFERQUEUE", "SL_IID_ANDROIDCONFIGURATION",
];

pub fn iid_tag(name: &str) -> u64 { name.bytes().fold(0u64, |h, b| h.wrapping_mul(131).wrapping_add(b as u64)) }

// (symbol, args, returns). Every vtable slot is one of these thunks.
pub const SL_ABI: &[(&str, &[T], T)] = &[
    ("slCreateEngine", &[P, U32, P, U32, P, P], U32),
    ("stride_sl_unsupported", &[P], U32),
    ("stride_sl_obj_Realize", &[P, U32], U32),
    ("stride_sl_obj_GetState", &[P, P], U32),
    ("stride_sl_obj_GetInterface", &[P, P, P], U32),
    ("stride_sl_obj_RegisterCallback", &[P, P, P], U32),
    ("stride_sl_obj_AbortAsyncOperation", &[P], U32),
    ("stride_sl_obj_Destroy", &[P], T::U64),
    ("stride_sl_eng_CreateAudioPlayer", &[P, P, P, P, U32, P, P], U32),
    ("stride_sl_eng_CreateOutputMix", &[P, P, U32, P, P], U32),
    ("stride_sl_play_SetPlayState", &[P, U32], U32),
    ("stride_sl_play_GetPlayState", &[P, P], U32),
    ("stride_sl_play_GetDuration", &[P, P], U32),
    ("stride_sl_play_GetPosition", &[P, P], U32),
    ("stride_sl_play_RegisterCallback", &[P, P, P], U32),
    ("stride_sl_play_SetCallbackEventsMask", &[P, U32], U32),
    ("stride_sl_play_GetCallbackEventsMask", &[P, P], U32),
    ("stride_sl_bq_Enqueue", &[P, P, U32], U32),
    ("stride_sl_bq_Clear", &[P], U32),
    ("stride_sl_bq_GetState", &[P, P], U32),
    ("stride_sl_bq_RegisterCallback", &[P, P, P], U32),
    ("stride_sl_vol_SetVolumeLevel", &[P, I16], U32),
    ("stride_sl_vol_GetVolumeLevel", &[P, P], U32),
    ("stride_sl_vol_GetMaxVolumeLevel", &[P, P], U32),
    ("stride_sl_vol_SetMute", &[P, U32], U32),
    ("stride_sl_vol_GetMute", &[P, P], U32),
];
const I16: T = T::I32; // SLmillibel (int16) travels in a W register; sign-extended below

pub fn handles(name: &str) -> bool { SL_ABI.iter().any(|(n, _, _)| *n == name) }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Vt { Object, Engine, Play, Queue, Volume }

fn vtable_slots(vt: Vt) -> &'static [&'static str] {
    const U: &str = "stride_sl_unsupported";
    match vt {
        Vt::Object => &["stride_sl_obj_Realize", U, "stride_sl_obj_GetState", "stride_sl_obj_GetInterface",
            "stride_sl_obj_RegisterCallback", "stride_sl_obj_AbortAsyncOperation", "stride_sl_obj_Destroy", U, U, U],
        Vt::Engine => &[U, U, "stride_sl_eng_CreateAudioPlayer", U, U, U, U, "stride_sl_eng_CreateOutputMix", U, U, U, U, U, U, U],
        Vt::Play => &["stride_sl_play_SetPlayState", "stride_sl_play_GetPlayState", "stride_sl_play_GetDuration",
            "stride_sl_play_GetPosition", "stride_sl_play_RegisterCallback", "stride_sl_play_SetCallbackEventsMask",
            "stride_sl_play_GetCallbackEventsMask", U, U, U, U, U],
        Vt::Queue => &["stride_sl_bq_Enqueue", "stride_sl_bq_Clear", "stride_sl_bq_GetState", "stride_sl_bq_RegisterCallback"],
        Vt::Volume => &["stride_sl_vol_SetVolumeLevel", "stride_sl_vol_GetVolumeLevel", "stride_sl_vol_GetMaxVolumeLevel",
            "stride_sl_vol_SetMute", "stride_sl_vol_GetMute", U, U, U, U],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind { Engine, OutputMix, Player }

#[derive(Debug)]
struct Player {
    rate_hz: u32,
    channels: u32,
    bits: u32,
    max_buffers: u32,
    queue: VecDeque<(u64, u32)>,
    callback: u64,
    callback_ctx: u64,
    play_state: u32, // 1 stopped, 2 paused, 3 playing
    completed: u32,
    consumed_frames: u64,
    volume_mb: i32,
    mute: bool,
    event_mask: u32,
    bq_itf: u64,
    play_itf: u64,
    vol_itf: u64,
}

#[derive(Debug)]
struct Object { kind: Kind, realized: bool, player: Option<Player>, itfs: Vec<u64> }

#[derive(Debug, Default)]
pub struct SlState {
    /// Guest SVC thunk address per ABI symbol, filled by the linker after module load.
    pub thunks: HashMap<String, u64>,
    vtables: HashMap<u8, u64>,
    objects: HashMap<u64, Object>,
    /// interface cell -> (owning object cell, kind of interface)
    itf_owner: HashMap<u64, (u64, ItfKind)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItfKind { Engine, Play, Queue, Volume }

static ANY_PLAYING: AtomicBool = AtomicBool::new(false);
static SERVICING: AtomicBool = AtomicBool::new(false);

/// Cheap check used on every ABI dispatch.
pub fn service_needed() -> bool { ANY_PLAYING.load(Ordering::Relaxed) }

fn vt_key(vt: Vt) -> u8 { vt as u8 }

fn vtable_address(state: &mut SlState, memory: &mut GuestMemory, vt: Vt) -> Result<u64, String> {
    if let Some(a) = state.vtables.get(&vt_key(vt)) { return Ok(*a); }
    let slots = vtable_slots(vt);
    let base = memory.heap_allocate(slots.len() * 8).map_err(err("OpenSL vtable"))?;
    for (i, name) in slots.iter().enumerate() {
        let thunk = *state.thunks.get(*name).ok_or_else(|| format!("OpenSL thunk {name} is not linked into the guest image"))?;
        memory.write_u64(base + i as u64 * 8, thunk).map_err(err("OpenSL vtable"))?;
    }
    state.vtables.insert(vt_key(vt), base);
    Ok(base)
}

fn new_cell(state: &mut SlState, memory: &mut GuestMemory, vt: Vt) -> Result<u64, String> {
    let table = vtable_address(state, memory, vt)?;
    let cell = memory.heap_allocate(8).map_err(err("OpenSL cell"))?;
    memory.write_u64(cell, table).map_err(err("OpenSL cell"))?;
    Ok(cell)
}

fn refresh_playing(state: &SlState) {
    let playing = state.objects.values().any(|o| o.player.as_ref().is_some_and(|p| p.play_state == 3));
    ANY_PLAYING.store(playing, Ordering::Relaxed);
}

fn read_iid(memory: &GuestMemory, id_pointer: u64) -> Option<&'static str> {
    let tag = memory.read_u64(id_pointer).ok()?;
    IID_NAMES.iter().copied().find(|n| iid_tag(n) == tag)
}

fn supports(kind: Kind, iid: &str, is_bq_player: bool) -> Option<ItfKind> {
    match (kind, iid) {
        (Kind::Engine, "SL_IID_ENGINE") => Some(ItfKind::Engine),
        (Kind::Player, "SL_IID_PLAY") => Some(ItfKind::Play),
        (Kind::Player, "SL_IID_VOLUME") => Some(ItfKind::Volume),
        (Kind::Player, "SL_IID_BUFFERQUEUE") | (Kind::Player, "SL_IID_ANDROIDSIMPLEBUFFERQUEUE") if is_bq_player => Some(ItfKind::Queue),
        _ => None,
    }
}

/// Checks the interface-id/required arrays of a Create* call. Returns the status.
fn check_requested(memory: &GuestMemory, kind: Kind, count: u64, ids: u64, required: u64, is_bq: bool) -> Result<u64, String> {
    if count > 32 { return Ok(SL_RESULT_PARAMETER_INVALID); }
    for i in 0..count {
        let id_ptr = memory.read_u64(ids + i * 8).map_err(err("OpenSL interface ids"))?;
        let req = memory.read_u32(required + i * 4).map_err(err("OpenSL required flags"))?;
        let supported = read_iid(memory, id_ptr).and_then(|n| supports(kind, n, is_bq)).is_some();
        if !supported && req != 0 { return Ok(SL_RESULT_FEATURE_UNSUPPORTED); }
    }
    Ok(SL_RESULT_SUCCESS)
}

pub fn call(name: &str, args: &[Arm64AbiValue], memory: &mut GuestMemory, libc: &SharedLibcState) -> Result<Ret, String> {
    let int = |i: usize| -> u64 { match args.get(i) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let u32v = |i: usize| -> u32 { int(i) as u32 };
    let ok = |v: u64| Ok(Ret::Int(v));
    let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
    let state = &mut guard.sl;
    match name {
        "stride_sl_unsupported" => ok(SL_RESULT_FEATURE_UNSUPPORTED),
        "slCreateEngine" => {
            let out = int(0);
            if out == 0 { return ok(SL_RESULT_PARAMETER_INVALID); }
            let cell = new_cell(state, memory, Vt::Object)?;
            state.objects.insert(cell, Object { kind: Kind::Engine, realized: false, player: None, itfs: vec![] });
            memory.write_u64(out, cell).map_err(err("slCreateEngine"))?;
            ok(SL_RESULT_SUCCESS)
        }
        "stride_sl_obj_Realize" => {
            match state.objects.get_mut(&int(0)) { Some(o) => { o.realized = true; ok(SL_RESULT_SUCCESS) } None => ok(SL_RESULT_PARAMETER_INVALID) }
        }
        "stride_sl_obj_GetState" => {
            let Some(o) = state.objects.get(&int(0)) else { return ok(SL_RESULT_PARAMETER_INVALID) };
            if int(1) == 0 { return ok(SL_RESULT_PARAMETER_INVALID); }
            memory.write_u32(int(1), if o.realized { 3 } else { 1 }).map_err(err("GetState"))?; // SL_OBJECT_STATE_REALIZED=3, UNREALIZED=1
            ok(SL_RESULT_SUCCESS)
        }
        "stride_sl_obj_RegisterCallback" => ok(if state.objects.contains_key(&int(0)) { SL_RESULT_SUCCESS } else { SL_RESULT_PARAMETER_INVALID }),
        "stride_sl_obj_AbortAsyncOperation" => ok(SL_RESULT_SUCCESS), // Realize is synchronous: nothing is ever pending
        "stride_sl_obj_GetInterface" => {
            let obj_cell = int(0);
            let (kind, realized, is_bq) = match state.objects.get(&obj_cell) {
                Some(o) => (o.kind, o.realized, o.player.as_ref().is_some_and(|p| p.bq_itf != u64::MAX)),
                None => return ok(SL_RESULT_PARAMETER_INVALID),
            };
            if !realized { return ok(SL_RESULT_PRECONDITIONS_VIOLATED); }
            if int(2) == 0 { return ok(SL_RESULT_PARAMETER_INVALID); }
            let Some(iid) = read_iid(memory, int(1)) else { return ok(SL_RESULT_FEATURE_UNSUPPORTED) };
            let Some(itf_kind) = supports(kind, iid, is_bq) else { return ok(SL_RESULT_FEATURE_UNSUPPORTED) };
            let existing = state.itf_owner.iter().find(|(_, (o, k))| *o == obj_cell && *k == itf_kind).map(|(c, _)| *c);
            let cell = match existing {
                Some(c) => c,
                None => {
                    let vt = match itf_kind { ItfKind::Engine => Vt::Engine, ItfKind::Play => Vt::Play, ItfKind::Queue => Vt::Queue, ItfKind::Volume => Vt::Volume };
                    let c = new_cell(state, memory, vt)?;
                    state.itf_owner.insert(c, (obj_cell, itf_kind));
                    if let Some(o) = state.objects.get_mut(&obj_cell) {
                        o.itfs.push(c);
                        if let Some(p) = o.player.as_mut() {
                            match itf_kind { ItfKind::Play => p.play_itf = c, ItfKind::Queue => p.bq_itf = c, ItfKind::Volume => p.vol_itf = c, _ => {} }
                        }
                    }
                    c
                }
            };
            memory.write_u64(int(2), cell).map_err(err("GetInterface"))?;
            ok(SL_RESULT_SUCCESS)
        }
        "stride_sl_obj_Destroy" => {
            if let Some(o) = state.objects.remove(&int(0)) { for c in o.itfs { state.itf_owner.remove(&c); } }
            refresh_playing(state);
            ok(0)
        }
        "stride_sl_eng_CreateOutputMix" => {
            let (out, count, ids, req) = (int(1), u32v(2) as u64, int(3), int(4));
            if out == 0 { return ok(SL_RESULT_PARAMETER_INVALID); }
            let status = check_requested(memory, Kind::OutputMix, count, ids, req, false)?;
            if status != 0 { return ok(status); }
            let cell = new_cell(state, memory, Vt::Object)?;
            state.objects.insert(cell, Object { kind: Kind::OutputMix, realized: false, player: None, itfs: vec![] });
            memory.write_u64(out, cell).map_err(err("CreateOutputMix"))?;
            ok(SL_RESULT_SUCCESS)
        }
        "stride_sl_eng_CreateAudioPlayer" => {
            let (out, src, sink, count, ids, req) = (int(1), int(2), int(3), u32v(4) as u64, int(5), int(6));
            if out == 0 || src == 0 || sink == 0 { return ok(SL_RESULT_PARAMETER_INVALID); }
            let locator = memory.read_u64(src).map_err(err("CreateAudioPlayer"))?;
            let format = memory.read_u64(src + 8).map_err(err("CreateAudioPlayer"))?;
            if locator == 0 { return ok(SL_RESULT_PARAMETER_INVALID); }
            let locator_type = memory.read_u32(locator).map_err(err("CreateAudioPlayer"))?;
            if locator_type != LOCATOR_BUFFERQUEUE && locator_type != LOCATOR_ANDROID_BQ {
                return ok(SL_RESULT_CONTENT_UNSUPPORTED); // URI / asset-fd sources need a compressed-audio decoder
            }
            if format == 0 { return ok(SL_RESULT_PARAMETER_INVALID); }
            if memory.read_u32(format).map_err(err("CreateAudioPlayer"))? != FORMAT_PCM { return ok(SL_RESULT_CONTENT_UNSUPPORTED); }
            let max_buffers = memory.read_u32(locator + 4).map_err(err("CreateAudioPlayer"))?;
            let channels = memory.read_u32(format + 4).map_err(err("CreateAudioPlayer"))?;
            let rate_milli = memory.read_u32(format + 8).map_err(err("CreateAudioPlayer"))?;
            let bits = memory.read_u32(format + 12).map_err(err("CreateAudioPlayer"))?;
            let endianness = memory.read_u32(format + 24).map_err(err("CreateAudioPlayer"))?;
            if max_buffers == 0 || max_buffers > MAX_QUEUE_BUFFERS || !(1..=2).contains(&channels) || rate_milli < 1000
                || (bits != 8 && bits != 16) || endianness != 2 { // SL_BYTEORDER_LITTLEENDIAN = 2
                return ok(SL_RESULT_CONTENT_UNSUPPORTED);
            }
            let sink_locator = memory.read_u64(sink).map_err(err("CreateAudioPlayer"))?;
            if sink_locator == 0 || memory.read_u32(sink_locator).map_err(err("CreateAudioPlayer"))? != LOCATOR_OUTPUTMIX {
                return ok(SL_RESULT_CONTENT_UNSUPPORTED);
            }
            let status = check_requested(memory, Kind::Player, count, ids, req, true)?;
            if status != 0 { return ok(status); }
            let cell = new_cell(state, memory, Vt::Object)?;
            state.objects.insert(cell, Object {
                kind: Kind::Player, realized: false, itfs: vec![],
                player: Some(Player {
                    rate_hz: rate_milli / 1000, channels, bits, max_buffers, queue: VecDeque::new(), callback: 0, callback_ctx: 0,
                    play_state: 1, completed: 0, consumed_frames: 0, volume_mb: 0, mute: false, event_mask: 0,
                    bq_itf: 0, play_itf: 0, vol_itf: 0,
                }),
            });
            memory.write_u64(out, cell).map_err(err("CreateAudioPlayer"))?;
            ok(SL_RESULT_SUCCESS)
        }
        _ => {
            // Interface methods: the first argument is an interface cell.
            let Some((obj_cell, _)) = state.itf_owner.get(&int(0)).copied() else { return ok(SL_RESULT_PARAMETER_INVALID) };
            let Some(player) = state.objects.get_mut(&obj_cell).and_then(|o| o.player.as_mut()) else { return ok(SL_RESULT_PARAMETER_INVALID) };
            let result = match name {
                "stride_sl_play_SetPlayState" => {
                    let s = u32v(1);
                    if !(1..=3).contains(&s) { SL_RESULT_PARAMETER_INVALID } else {
                        player.play_state = s;
                        if s == 1 { player.queue.clear(); } // SL_PLAYSTATE_STOPPED releases queued buffers
                        SL_RESULT_SUCCESS
                    }
                }
                "stride_sl_play_GetPlayState" => write32(memory, int(1), player.play_state)?,
                "stride_sl_play_GetDuration" => write32(memory, int(1), 0xFFFF_FFFF)?, // SL_TIME_UNKNOWN for streamed PCM
                "stride_sl_play_GetPosition" => write32(memory, int(1), (player.consumed_frames * 1000 / player.rate_hz.max(1) as u64) as u32)?,
                "stride_sl_play_RegisterCallback" => SL_RESULT_SUCCESS, // stored-only: play events are never fired
                "stride_sl_play_SetCallbackEventsMask" => { player.event_mask = u32v(1); SL_RESULT_SUCCESS }
                "stride_sl_play_GetCallbackEventsMask" => write32(memory, int(1), player.event_mask)?,
                "stride_sl_bq_Enqueue" => {
                    if int(1) == 0 && u32v(2) != 0 { SL_RESULT_PARAMETER_INVALID }
                    else if player.queue.len() as u32 >= player.max_buffers { SL_RESULT_BUFFER_INSUFFICIENT }
                    else { player.queue.push_back((int(1), u32v(2))); SL_RESULT_SUCCESS }
                }
                "stride_sl_bq_Clear" => { player.queue.clear(); SL_RESULT_SUCCESS }
                "stride_sl_bq_GetState" => {
                    if int(1) == 0 { SL_RESULT_PARAMETER_INVALID } else {
                        memory.write_u32(int(1), player.queue.len() as u32).map_err(err("bq GetState"))?;
                        memory.write_u32(int(1) + 4, player.completed).map_err(err("bq GetState"))?;
                        SL_RESULT_SUCCESS
                    }
                }
                "stride_sl_bq_RegisterCallback" => { player.callback = int(1); player.callback_ctx = int(2); SL_RESULT_SUCCESS }
                "stride_sl_vol_SetVolumeLevel" => { player.volume_mb = int(1) as u32 as i32 as i16 as i32; SL_RESULT_SUCCESS }
                "stride_sl_vol_GetVolumeLevel" => {
                    if int(1) == 0 { SL_RESULT_PARAMETER_INVALID } else {
                        memory.write_u16(int(1), player.volume_mb as i16 as u16).map_err(err("GetVolumeLevel"))?; SL_RESULT_SUCCESS
                    }
                }
                "stride_sl_vol_GetMaxVolumeLevel" => {
                    if int(1) == 0 { SL_RESULT_PARAMETER_INVALID } else { memory.write_u16(int(1), 0).map_err(err("GetMaxVolumeLevel"))?; SL_RESULT_SUCCESS }
                }
                "stride_sl_vol_SetMute" => { player.mute = u32v(1) != 0; SL_RESULT_SUCCESS }
                "stride_sl_vol_GetMute" => write32(memory, int(1), player.mute as u32)?,
                other => return Err(format!("opensl symbol {other} has no implementation")),
            };
            refresh_playing(state);
            ok(result)
        }
    }
}

fn write32(memory: &mut GuestMemory, address: u64, value: u32) -> Result<u64, String> {
    if address == 0 { return Ok(SL_RESULT_PARAMETER_INVALID); }
    memory.write_u32(address, value).map_err(err("OpenSL out parameter"))?;
    Ok(SL_RESULT_SUCCESS)
}

/// A buffer-queue callback the dispatcher must run in guest context: `callback(itf_cell, context)`.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingCallback { pub function: u64, pub interface: u64, pub context: u64 }

/// Moves queued PCM of playing players into `audio_out` (keeping about `FRAMES_AHEAD` frames
/// queued) and returns the buffer-queue callbacks that are now due. Called by the dispatcher between
/// guest calls; returns nothing while another thread is already servicing.
pub fn take_ready_work(libc: &SharedLibcState, memory: &GuestMemory) -> Vec<PendingCallback> {
    if !service_needed() { return Vec::new(); }
    if SERVICING.swap(true, Ordering::Acquire) { return Vec::new(); }
    let work = take_ready_work_locked(libc, memory);
    SERVICING.store(false, Ordering::Release);
    work
}

fn take_ready_work_locked(libc: &SharedLibcState, memory: &GuestMemory) -> Vec<PendingCallback> {
    crate::audio_out::drain_by_clock();
    let Ok(mut guard) = libc.lock() else { return Vec::new() };
    let mut due = Vec::new();
    let mut budget = MAX_BUFFERS_PER_SERVICE;
    for object in guest_players(&mut guard.sl) {
        let Some(player) = object.player.as_mut() else { continue };
        while player.play_state == 3 && budget > 0 && crate::audio_out::queued_frames() < FRAMES_AHEAD {
            let Some((address, size)) = player.queue.pop_front() else { break };
            budget -= 1;
            let bytes = memory.read_bytes(address, size as usize).unwrap_or_default(); // unreadable buffer: consumed as silence
            let samples: Vec<i16> = if player.bits == 16 {
                bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
            } else {
                bytes.iter().map(|b| ((*b as i16) - 128) << 8).collect()
            };
            let gain = if player.mute { 0.0 } else { 10f32.powf(player.volume_mb.min(0) as f32 / 2000.0) };
            if !crate::audio_out::push(player.rate_hz, player.channels, &samples, gain) {
                player.queue.push_front((address, size)); // sink full: retry on the next service
                break;
            }
            player.consumed_frames += (samples.len() / player.channels as usize) as u64;
            player.completed = player.completed.wrapping_add(1);
            if player.callback != 0 && player.bq_itf != 0 {
                due.push(PendingCallback { function: player.callback, interface: player.bq_itf, context: player.callback_ctx });
            }
        }
    }
    due
}

fn guest_players(state: &mut SlState) -> impl Iterator<Item = &mut Object> {
    state.objects.values_mut().filter(|o| o.player.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Rig { memory: GuestMemory, libc: SharedLibcState }

    fn rig() -> Rig {
        let mut memory = GuestMemory::new(0x1000, 8 << 20).unwrap();
        memory.configure_heap(4 << 20).unwrap();
        let libc: SharedLibcState = Mutex::new(Default::default());
        {
            let mut g = libc.lock().unwrap();
            for (i, (name, _, _)) in SL_ABI.iter().enumerate() { g.sl.thunks.insert(name.to_string(), 0x7000_0000 + i as u64 * 8); }
        }
        Rig { memory, libc }
    }

    impl Rig {
        fn call(&mut self, name: &str, args: &[u64]) -> u64 {
            let a: Vec<Arm64AbiValue> = args.iter().map(|v| Arm64AbiValue::Integer(*v)).collect();
            match call(name, &a, &mut self.memory, &self.libc).unwrap() { Ret::Int(v) => v, _ => panic!() }
        }
        fn alloc(&mut self, n: usize) -> u64 { self.memory.heap_allocate(n).unwrap() }
        fn iid(&mut self, name: &str) -> u64 {
            let a = self.alloc(16);
            self.memory.write_u64(a, iid_tag(name)).unwrap();
            a
        }
        /// Resolves `(*itf)->slots[index]` back to the ABI symbol name through the thunk map.
        fn slot_name(&self, itf: u64, index: u64) -> String {
            let table = self.memory.read_u64(itf).unwrap();
            let thunk = self.memory.read_u64(table + index * 8).unwrap();
            let g = self.libc.lock().unwrap();
            g.sl.thunks.iter().find(|(_, a)| **a == thunk).map(|(n, _)| n.clone()).unwrap()
        }
        fn pcm_player(&mut self, rate_milli: u32, channels: u32, bits: u32, buffers: u32) -> (u64, u64, u64) {
            let engine_out = self.alloc(8);
            assert_eq!(self.call("slCreateEngine", &[engine_out, 0, 0, 0, 0, 0]), 0);
            let engine_obj = self.memory.read_u64(engine_out).unwrap();
            assert_eq!(self.call("stride_sl_obj_Realize", &[engine_obj, 0]), 0);
            let eng_iid = self.iid("SL_IID_ENGINE");
            let eng_out = self.alloc(8);
            assert_eq!(self.call("stride_sl_obj_GetInterface", &[engine_obj, eng_iid, eng_out]), 0);
            let engine = self.memory.read_u64(eng_out).unwrap();
            let mix_out = self.alloc(8);
            assert_eq!(self.call("stride_sl_eng_CreateOutputMix", &[engine, mix_out, 0, 0, 0]), 0);
            let mix = self.memory.read_u64(mix_out).unwrap();
            self.call("stride_sl_obj_Realize", &[mix, 0]);
            // data structures
            let bq_loc = self.alloc(8);
            self.memory.write_u32(bq_loc, LOCATOR_ANDROID_BQ).unwrap();
            self.memory.write_u32(bq_loc + 4, buffers).unwrap();
            let fmt = self.alloc(32);
            for (i, v) in [FORMAT_PCM, channels, rate_milli, bits, bits, 0, 2].iter().enumerate() { self.memory.write_u32(fmt + i as u64 * 4, *v).unwrap(); }
            let src = self.alloc(16);
            self.memory.write_u64(src, bq_loc).unwrap();
            self.memory.write_u64(src + 8, fmt).unwrap();
            let mix_loc = self.alloc(16);
            self.memory.write_u32(mix_loc, LOCATOR_OUTPUTMIX).unwrap();
            self.memory.write_u64(mix_loc + 8, mix).unwrap();
            let sink = self.alloc(16);
            self.memory.write_u64(sink, mix_loc).unwrap();
            let ids = self.alloc(16);
            let (bq_id, play_id) = (self.iid("SL_IID_ANDROIDSIMPLEBUFFERQUEUE"), self.iid("SL_IID_PLAY"));
            self.memory.write_u64(ids, bq_id).unwrap();
            self.memory.write_u64(ids + 8, play_id).unwrap();
            let req = self.alloc(8);
            self.memory.write_u32(req, 1).unwrap();
            self.memory.write_u32(req + 4, 1).unwrap();
            let player_out = self.alloc(8);
            assert_eq!(self.call("stride_sl_eng_CreateAudioPlayer", &[engine, player_out, src, sink, 2, ids, req]), 0);
            let player = self.memory.read_u64(player_out).unwrap();
            assert_eq!(self.call("stride_sl_obj_Realize", &[player, 0]), 0);
            let (play_out, bq_out) = (self.alloc(8), self.alloc(8));
            assert_eq!(self.call("stride_sl_obj_GetInterface", &[player, play_id, play_out]), 0);
            assert_eq!(self.call("stride_sl_obj_GetInterface", &[player, bq_id, bq_out]), 0);
            (player, self.memory.read_u64(play_out).unwrap(), self.memory.read_u64(bq_out).unwrap())
        }
    }

    #[test]
    fn vtables_point_at_the_right_thunks_and_unsupported_slots_fail_closed() {
        let mut r = rig();
        let (player, play, bq) = r.pcm_player(44_100_000, 2, 16, 2);
        assert_eq!(r.slot_name(player, 0), "stride_sl_obj_Realize");
        assert_eq!(r.slot_name(player, 6), "stride_sl_obj_Destroy");
        assert_eq!(r.slot_name(play, 0), "stride_sl_play_SetPlayState");
        assert_eq!(r.slot_name(bq, 0), "stride_sl_bq_Enqueue");
        assert_eq!(r.slot_name(bq, 3), "stride_sl_bq_RegisterCallback");
        assert_eq!(r.slot_name(play, 7), "stride_sl_unsupported");
        assert_eq!(r.call("stride_sl_unsupported", &[play]), SL_RESULT_FEATURE_UNSUPPORTED);
        // GetInterface is stable and rejects unknown/unsupported interfaces
        let (again, vol_out) = (r.alloc(8), r.alloc(8));
        let play_id = r.iid("SL_IID_PLAY");
        assert_eq!(r.call("stride_sl_obj_GetInterface", &[player, play_id, again]), 0);
        assert_eq!(r.memory.read_u64(again).unwrap(), play);
        let rec = r.iid("SL_IID_RECORD");
        assert_eq!(r.call("stride_sl_obj_GetInterface", &[player, rec, vol_out]), SL_RESULT_FEATURE_UNSUPPORTED);
    }

    #[test]
    fn unrealized_objects_refuse_interfaces_and_compressed_sources_are_unsupported() {
        let mut r = rig();
        let out = r.alloc(8);
        r.call("slCreateEngine", &[out, 0, 0, 0, 0, 0]);
        let engine_obj = r.memory.read_u64(out).unwrap();
        let (id, itf) = (r.iid("SL_IID_ENGINE"), r.alloc(8));
        assert_eq!(r.call("stride_sl_obj_GetInterface", &[engine_obj, id, itf]), SL_RESULT_PRECONDITIONS_VIOLATED);
        let state = r.alloc(4);
        r.call("stride_sl_obj_GetState", &[engine_obj, state]);
        assert_eq!(r.memory.read_u32(state).unwrap(), 1);
        r.call("stride_sl_obj_Realize", &[engine_obj, 0]);
        r.call("stride_sl_obj_GetState", &[engine_obj, state]);
        assert_eq!(r.memory.read_u32(state).unwrap(), 3);
        r.call("stride_sl_obj_GetInterface", &[engine_obj, id, itf]);
        let engine = r.memory.read_u64(itf).unwrap();
        // URI locator (type 2) => CONTENT_UNSUPPORTED
        let (loc, src, sink, po) = (r.alloc(8), r.alloc(16), r.alloc(16), r.alloc(8));
        r.memory.write_u32(loc, 2).unwrap();
        r.memory.write_u64(src, loc).unwrap();
        assert_eq!(r.call("stride_sl_eng_CreateAudioPlayer", &[engine, po, src, sink, 0, 0, 0]), SL_RESULT_CONTENT_UNSUPPORTED);
    }

    #[test]
    fn enqueued_pcm_reaches_the_sink_and_the_callback_is_scheduled_once_per_buffer() {
        let _g = crate::audio_out::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        crate::audio_out::reset_for_tests();
        let mut r = rig();
        let (_player, play, bq) = r.pcm_player(44_100_000, 2, 16, 2);
        // register callback (function 0xCAFE0, ctx 0x77)
        assert_eq!(r.call("stride_sl_bq_RegisterCallback", &[bq, 0xCAFE0, 0x77]), 0);
        let buf1 = r.alloc(400);
        let buf2 = r.alloc(400);
        let buf3 = r.alloc(400);
        for b in [buf1, buf2] { for i in 0..100u64 { r.memory.write_bytes(b + i * 4, &[0x10, 0x00, 0xF0, 0xFF]).unwrap(); } } // L=16, R=-16
        assert_eq!(r.call("stride_sl_bq_Enqueue", &[bq, buf1, 400]), 0);
        assert_eq!(r.call("stride_sl_bq_Enqueue", &[bq, buf2, 400]), 0);
        assert_eq!(r.call("stride_sl_bq_Enqueue", &[bq, buf3, 400]), SL_RESULT_BUFFER_INSUFFICIENT);
        let st = r.alloc(8);
        r.call("stride_sl_bq_GetState", &[bq, st]);
        assert_eq!(r.memory.read_u32(st).unwrap(), 2);
        // stopped: nothing is consumed
        assert!(take_ready_work(&r.libc, &r.memory).is_empty());
        assert_eq!(crate::audio_out::queued_frames(), 0);
        assert_eq!(r.call("stride_sl_play_SetPlayState", &[play, 3]), 0);
        assert!(service_needed());
        let work = take_ready_work(&r.libc, &r.memory);
        assert_eq!(work.len(), 2);
        assert_eq!(work[0], PendingCallback { function: 0xCAFE0, interface: bq, context: 0x77 });
        assert_eq!(crate::audio_out::queued_frames(), 200);
        let mut out = [0i16; 4];
        crate::audio_out::pull(&mut out);
        assert_eq!(out, [16, -16, 16, -16]);
        r.call("stride_sl_bq_GetState", &[bq, st]);
        assert_eq!((r.memory.read_u32(st).unwrap(), r.memory.read_u32(st + 4).unwrap()), (0, 2));
        let pos = r.alloc(4);
        r.call("stride_sl_play_GetPosition", &[play, pos]);
        assert_eq!(r.memory.read_u32(pos).unwrap(), 200 * 1000 / 44_100);
        // pausing stops consumption; stopping clears the queue
        r.call("stride_sl_bq_Enqueue", &[bq, buf1, 400]);
        r.call("stride_sl_play_SetPlayState", &[play, 2]);
        assert!(!service_needed());
        r.call("stride_sl_play_SetPlayState", &[play, 1]);
        r.call("stride_sl_bq_GetState", &[bq, st]);
        assert_eq!(r.memory.read_u32(st).unwrap(), 0);
    }

    #[test]
    fn mute_and_volume_scale_the_pushed_samples_and_eight_bit_pcm_is_converted() {
        let _g = crate::audio_out::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        crate::audio_out::reset_for_tests();
        let mut r = rig();
        let (player, play, bq) = r.pcm_player(8_000_000, 1, 8, 4);
        let vol_id = r.iid("SL_IID_VOLUME");
        let out = r.alloc(8);
        // volume interface was not requested at creation but Android exposes it on players by default:
        // supported here too.
        assert_eq!(r.call("stride_sl_obj_GetInterface", &[player, vol_id, out]), 0);
        let vol = r.memory.read_u64(out).unwrap();
        assert_eq!(r.call("stride_sl_vol_SetMute", &[vol, 1]), 0);
        let buf = r.alloc(16);
        r.memory.write_bytes(buf, &[255u8; 16]).unwrap();
        r.call("stride_sl_bq_Enqueue", &[bq, buf, 16]);
        r.call("stride_sl_play_SetPlayState", &[play, 3]);
        take_ready_work(&r.libc, &r.memory);
        let mut o = [9i16; 2];
        crate::audio_out::pull(&mut o);
        assert_eq!(o, [0, 0], "muted");
        crate::audio_out::pull(&mut vec![0i16; 4096]); // drain the rest of the muted buffer
        r.call("stride_sl_vol_SetMute", &[vol, 0]);
        r.call("stride_sl_vol_SetVolumeLevel", &[vol, (-6000i32) as u32 as u64]); // -60 dB => 0.001
        r.call("stride_sl_bq_Enqueue", &[bq, buf, 16]);
        take_ready_work(&r.libc, &r.memory);
        crate::audio_out::pull(&mut o);
        // 8-bit 255 => (255-128)<<8 = 32512; scaled by 10^-3 ~ 32
        assert!((o[0] - 32).abs() <= 1, "got {}", o[0]);
        r.call("stride_sl_play_SetPlayState", &[play, 1]);
    }

    #[test]
    fn destroy_removes_the_object_and_its_interfaces() {
        let mut r = rig();
        let (player, play, _bq) = r.pcm_player(44_100_000, 2, 16, 2);
        assert_eq!(r.call("stride_sl_obj_Destroy", &[player]), 0);
        assert_eq!(r.call("stride_sl_play_GetPlayState", &[play, 0]), SL_RESULT_PARAMETER_INVALID);
        assert_eq!(r.call("stride_sl_obj_Realize", &[player, 0]), SL_RESULT_PARAMETER_INVALID);
    }
}
