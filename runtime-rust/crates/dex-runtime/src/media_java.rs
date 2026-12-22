//! Real `android.media.SoundPool` and `android.media.MediaPlayer` (raw-resource / asset sources):
//! clips are decoded (WAV, Ogg Vorbis) from the package and played through `audio_out` voices.
//!
//! Limits (explicit, never faked): MP3/AAC sources fail to load (SoundPool returns 0, MediaPlayer
//! creation yields null / throws); `OnLoadCompleteListener` / `OnCompletionListener` callbacks are
//! never invoked; AssetFileDescriptor, URI and FileDescriptor sources are not supported; SoundPool
//! playback rate is ignored (1.0 only); `priority` is ignored.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::audio_mixer::PcmClip;
use crate::jni::{JniEnv, JniNativeRegistry};
use crate::resource_api::SharedAssets;
use crate::resource_jni::SharedResourceCatalog;
use crate::types::Value;

const SOUND_POOL: &str = "Landroid/media/SoundPool;";
const MEDIA_PLAYER: &str = "Landroid/media/MediaPlayer;";
const CONTEXT: &str = "Landroid/content/Context;";
const PLAYER_FIELD: &str = "__stride_player_id";

type Clip = Arc<Vec<i16>>;

#[derive(Default)]
struct Media {
    next_id: i32,
    sounds: HashMap<i32, Clip>,
    streams: HashMap<i32, u32>, // SoundPool stream id -> audio_out voice
    players: HashMap<i32, Player>,
}

#[derive(Default)]
struct Player {
    clip: Option<Clip>,
    voice: Option<u32>,
    looping: bool,
    volume: [f32; 2],
    paused: bool,
}

static MEDIA: Mutex<Option<Media>> = Mutex::new(None);

fn with_media<R>(f: impl FnOnce(&mut Media) -> R) -> R {
    let mut guard = MEDIA.lock().unwrap_or_else(|p| p.into_inner());
    f(guard.get_or_insert_with(|| Media { next_id: 1, ..Default::default() }))
}

fn decode_bytes(bytes: &[u8]) -> Result<Clip, String> {
    let clip = PcmClip::decode_auto(bytes)?;
    let samples: Vec<i16> = clip.stereo_frames.iter().map(|v| (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16).collect();
    crate::audio_out::to_output_format(clip.sample_rate, 2, &samples).ok_or_else(|| "unsupported clip format".to_owned())
}

fn asset_bytes(assets: &SharedAssets, name: &str) -> Option<Arc<[u8]>> {
    let guard = assets.lock().ok()?;
    let trimmed = name.trim_start_matches('/');
    guard.get(name).or_else(|| guard.get(trimmed)).or_else(|| guard.get(trimmed.strip_prefix("android_asset/").unwrap_or(trimmed))).cloned()
}

fn resource_clip(catalog: &SharedResourceCatalog, assets: &SharedAssets, id: u32) -> Result<Clip, String> {
    let path = catalog.lock().map_err(|_| "catalog lock poisoned")?.file(id).map(str::to_owned)
        .ok_or_else(|| format!("raw resource 0x{id:08x} not found"))?;
    let bytes = asset_bytes(assets, &path).ok_or_else(|| format!("resource file {path} is not in the package"))?;
    decode_bytes(&bytes)
}

fn path_clip(assets: &SharedAssets, path: &str) -> Result<Clip, String> {
    let bytes = asset_bytes(assets, path).ok_or_else(|| format!("audio file {path} is not in the package"))?;
    decode_bytes(&bytes)
}

fn gain(v: f32) -> f32 { if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 } }

fn player_id(env: &JniEnv<'_>, args: &[Value]) -> Result<i32, String> {
    let this = args.first().and_then(Value::as_object).filter(|o| *o != 0).ok_or("MediaPlayer receiver is null")?;
    env.get_object_field(this, PLAYER_FIELD).map(|v| v.as_int()).map_err(|_| "java.lang.IllegalStateException: MediaPlayer has no source".to_owned())
}

fn new_player(env: &mut JniEnv<'_>, this: u32, clip: Option<Clip>) -> Result<(), String> {
    let id = with_media(|m| { let id = m.next_id; m.next_id += 1; m.players.insert(id, Player { clip, volume: [1.0, 1.0], ..Default::default() }); id });
    env.set_object_field(this, PLAYER_FIELD, Value::Int(id))
}

pub fn register_media_api(jni: &mut JniNativeRegistry, catalog: SharedResourceCatalog, assets: SharedAssets) {
    // ---- SoundPool ----
    {
        let (catalog, assets) = (catalog.clone(), assets.clone());
        jni.register(SOUND_POOL, "load", "(Landroid/content/Context;II)I", move |_env, args| {
            let id = args.get(2).map(Value::as_int).unwrap_or(0) as u32;
            Ok(Some(Value::Int(match resource_clip(&catalog, &assets, id) {
                Ok(clip) => with_media(|m| { let sid = m.next_id; m.next_id += 1; m.sounds.insert(sid, clip); sid }),
                Err(_) => 0, // Android's documented failure value
            })))
        });
    }
    {
        let assets = assets.clone();
        jni.register(SOUND_POOL, "load", "(Ljava/lang/String;I)I", move |env, args| {
            let path = args.get(1).and_then(Value::as_object).and_then(|o| env.heap.get_string(o).ok()).map(str::to_owned);
            let clip = path.as_deref().map(|p| path_clip(&assets, p));
            Ok(Some(Value::Int(match clip {
                Some(Ok(clip)) => with_media(|m| { let sid = m.next_id; m.next_id += 1; m.sounds.insert(sid, clip); sid }),
                _ => 0,
            })))
        });
    }
    jni.register(SOUND_POOL, "unload", "(I)Z", |_env, args| {
        let id = args.get(1).map(Value::as_int).unwrap_or(0);
        Ok(Some(Value::Int(with_media(|m| m.sounds.remove(&id).is_some()) as i32)))
    });
    jni.register(SOUND_POOL, "play", "(IFFIIF)I", |_env, args| {
        let (sound, left, right, looped) = (
            args.get(1).map(Value::as_int).unwrap_or(0), gain(args.get(2).map(Value::as_float).unwrap_or(1.0)),
            gain(args.get(3).map(Value::as_float).unwrap_or(1.0)), args.get(5).map(Value::as_int).unwrap_or(0),
        );
        Ok(Some(Value::Int(with_media(|m| {
            let Some(clip) = m.sounds.get(&sound).cloned() else { return 0 }; // not loaded: 0 = no stream
            let voice = crate::audio_out::voice_start(clip, [left, right], looped != 0, 0);
            let stream = m.next_id;
            m.next_id += 1;
            m.streams.insert(stream, voice);
            stream
        }))))
    });
    for (name, paused) in [("pause", Some(true)), ("resume", Some(false)), ("stop", None)] {
        jni.register(SOUND_POOL, name, "(I)V", move |_env, args| {
            let stream = args.get(1).map(Value::as_int).unwrap_or(0);
            with_media(|m| match (paused, m.streams.get(&stream).copied()) {
                (Some(p), Some(v)) => crate::audio_out::voice_set_paused(v, p),
                (None, Some(v)) => { crate::audio_out::voice_stop(v); m.streams.remove(&stream); }
                _ => {}
            });
            Ok(None)
        });
    }
    jni.register(SOUND_POOL, "setVolume", "(IFF)V", |_env, args| {
        let stream = args.get(1).map(Value::as_int).unwrap_or(0);
        let g = [gain(args.get(2).map(Value::as_float).unwrap_or(1.0)), gain(args.get(3).map(Value::as_float).unwrap_or(1.0))];
        with_media(|m| if let Some(v) = m.streams.get(&stream) { crate::audio_out::voice_set_gain(*v, g) });
        Ok(None)
    });
    jni.register(SOUND_POOL, "setLoop", "(II)V", |_env, args| {
        let (stream, looped) = (args.get(1).map(Value::as_int).unwrap_or(0), args.get(2).map(Value::as_int).unwrap_or(0));
        with_media(|m| if let Some(v) = m.streams.get(&stream) { crate::audio_out::voice_set_looping(*v, looped != 0) });
        Ok(None)
    });
    jni.register(SOUND_POOL, "release", "()V", |_env, _args| {
        with_media(|m| { for v in m.streams.drain().map(|(_, v)| v) { crate::audio_out::voice_stop(v); } m.sounds.clear(); });
        Ok(None)
    });

    // ---- MediaPlayer ----
    {
        let (catalog, assets) = (catalog.clone(), assets.clone());
        jni.register(MEDIA_PLAYER, "create", "(Landroid/content/Context;I)Landroid/media/MediaPlayer;", move |env, args| {
            let id = args.get(1).map(Value::as_int).unwrap_or(0) as u32;
            let Ok(clip) = resource_clip(&catalog, &assets, id) else { return Ok(Some(Value::Object(0))) }; // Android returns null on failure
            let this = env.heap.allocate_instance(MEDIA_PLAYER).map_err(|e| format!("MediaPlayer allocation failed: {e:?}"))?;
            new_player(env, this, Some(clip))?;
            Ok(Some(Value::Object(this)))
        });
    }
    jni.register(MEDIA_PLAYER, "<init>", "()V", |env, args| {
        let this = args.first().and_then(Value::as_object).filter(|o| *o != 0).ok_or("MediaPlayer receiver is null")?;
        new_player(env, this, None)?;
        Ok(None)
    });
    {
        let assets = assets.clone();
        jni.register(MEDIA_PLAYER, "setDataSource", "(Ljava/lang/String;)V", move |env, args| {
            let id = player_id(env, args)?;
            let path = args.get(1).and_then(Value::as_object).and_then(|o| env.heap.get_string(o).ok()).map(str::to_owned)
                .ok_or("java.lang.IllegalArgumentException: null data source")?;
            let clip = path_clip(&assets, &path).map_err(|e| format!("java.io.IOException: {e}"))?;
            with_media(|m| if let Some(p) = m.players.get_mut(&id) { p.clip = Some(clip); });
            Ok(None)
        });
    }
    for name in ["prepare", "prepareAsync"] {
        jni.register(MEDIA_PLAYER, name, "()V", |env, args| {
            let id = player_id(env, args)?;
            if with_media(|m| m.players.get(&id).is_some_and(|p| p.clip.is_some())) { Ok(None) }
            else { Err("java.lang.IllegalStateException: MediaPlayer has no data source".into()) }
        });
    }
    jni.register(MEDIA_PLAYER, "start", "()V", |env, args| {
        let id = player_id(env, args)?;
        with_media(|m| {
            let Some(p) = m.players.get_mut(&id) else { return Err("java.lang.IllegalStateException: MediaPlayer released".to_owned()) };
            let Some(clip) = p.clip.clone() else { return Err("java.lang.IllegalStateException: MediaPlayer has no data source".to_owned()) };
            match p.voice.filter(|v| crate::audio_out::voice_active(*v)) {
                Some(v) if p.paused => { crate::audio_out::voice_set_paused(v, false); }
                Some(_) => {}
                None => { p.voice = Some(crate::audio_out::voice_start(clip, p.volume, p.looping, 0)); }
            }
            p.paused = false;
            Ok(None)
        })
    });
    jni.register(MEDIA_PLAYER, "pause", "()V", |env, args| {
        let id = player_id(env, args)?;
        with_media(|m| if let Some(p) = m.players.get_mut(&id) { if let Some(v) = p.voice { crate::audio_out::voice_set_paused(v, true); p.paused = true; } });
        Ok(None)
    });
    for name in ["stop", "reset"] {
        jni.register(MEDIA_PLAYER, name, "()V", |env, args| {
            let id = player_id(env, args)?;
            with_media(|m| if let Some(p) = m.players.get_mut(&id) { if let Some(v) = p.voice.take() { crate::audio_out::voice_stop(v); } p.paused = false; });
            Ok(None)
        });
    }
    jni.register(MEDIA_PLAYER, "release", "()V", |env, args| {
        let id = player_id(env, args)?;
        with_media(|m| if let Some(p) = m.players.remove(&id) { if let Some(v) = p.voice { crate::audio_out::voice_stop(v); } });
        Ok(None)
    });
    jni.register(MEDIA_PLAYER, "setLooping", "(Z)V", |env, args| {
        let (id, looped) = (player_id(env, args)?, args.get(1).map(Value::as_int).unwrap_or(0) != 0);
        with_media(|m| if let Some(p) = m.players.get_mut(&id) { p.looping = looped; if let Some(v) = p.voice { crate::audio_out::voice_set_looping(v, looped); } });
        Ok(None)
    });
    jni.register(MEDIA_PLAYER, "setVolume", "(FF)V", |env, args| {
        let id = player_id(env, args)?;
        let g = [gain(args.get(1).map(Value::as_float).unwrap_or(1.0)), gain(args.get(2).map(Value::as_float).unwrap_or(1.0))];
        with_media(|m| if let Some(p) = m.players.get_mut(&id) { p.volume = g; if let Some(v) = p.voice { crate::audio_out::voice_set_gain(v, g); } });
        Ok(None)
    });
    jni.register(MEDIA_PLAYER, "isPlaying", "()Z", |env, args| {
        let id = player_id(env, args)?;
        Ok(Some(Value::Int(with_media(|m| m.players.get(&id).is_some_and(|p| !p.paused && p.voice.is_some_and(crate::audio_out::voice_active))) as i32)))
    });
    jni.register(MEDIA_PLAYER, "getDuration", "()I", |env, args| {
        let id = player_id(env, args)?;
        Ok(Some(Value::Int(with_media(|m| m.players.get(&id).and_then(|p| p.clip.as_ref()).map(|c| (c.len() / 2 * 1000 / crate::audio_out::OUT_RATE as usize) as i32).unwrap_or(0)))))
    });
    jni.register(MEDIA_PLAYER, "getCurrentPosition", "()I", |env, args| {
        let id = player_id(env, args)?;
        Ok(Some(Value::Int(with_media(|m| m.players.get(&id).and_then(|p| p.voice).and_then(crate::audio_out::voice_position).map(|f| (f * 1000 / crate::audio_out::OUT_RATE as usize) as i32).unwrap_or(0)))))
    });
    jni.register(MEDIA_PLAYER, "seekTo", "(I)V", |env, args| {
        let (id, ms) = (player_id(env, args)?, args.get(1).map(Value::as_int).unwrap_or(0).max(0) as usize);
        let frame = ms * crate::audio_out::OUT_RATE as usize / 1000;
        with_media(|m| if let Some(v) = m.players.get(&id).and_then(|p| p.voice) { crate::audio_out::voice_seek(v, frame) });
        Ok(None)
    });
    let _ = CONTEXT;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::ManagedHeap;

    fn invoke(jni: &JniNativeRegistry, env: &mut JniEnv, class: &str, name: &str, proto: &str, args: &[Value]) -> Result<Option<Value>, String> {
        let handler = jni.find(class, name, proto).unwrap_or_else(|| panic!("{class}.{name}{proto} is not registered")).clone();
        handler(env, args)
    }

    fn setup() -> (JniNativeRegistry, SharedAssets) {
        let assets = SharedAssets::default();
        let ogg = std::fs::read(format!("{}/tests/fixtures/audio/tone_mono.ogg", env!("CARGO_MANIFEST_DIR"))).unwrap();
        assets.lock().unwrap().insert("sfx/tone.ogg".into(), ogg.into());
        assets.lock().unwrap().insert("sfx/song.mp3".into(), b"ID3\x04\0\0\0\0\0\0".to_vec().into());
        let mut jni = JniNativeRegistry::new();
        let catalog: SharedResourceCatalog = Arc::new(Mutex::new(crate::resources::ResourceCatalog::default()));
        register_media_api(&mut jni, catalog, assets.clone());
        (jni, assets)
    }

    #[test]
    fn soundpool_loads_plays_and_stops_real_ogg_and_reports_failures_honestly() {
        let _g = crate::audio_out::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        crate::audio_out::reset_for_tests();
        let (jni, _assets) = setup();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let call = |env: &mut JniEnv, name: &str, proto: &str, args: &[Value]| invoke(&jni, env, SOUND_POOL, name, proto, args).unwrap().unwrap_or(Value::Null);
        let pool = env.heap.allocate_instance(SOUND_POOL).unwrap();
        let path = env.heap.allocate_string("sfx/tone.ogg").unwrap();
        let sound = call(&mut env, "load", "(Ljava/lang/String;I)I", &[Value::Object(pool), Value::Object(path), Value::Int(1)]).as_int();
        assert!(sound > 0);
        let mp3 = env.heap.allocate_string("sfx/song.mp3").unwrap();
        assert_eq!(call(&mut env, "load", "(Ljava/lang/String;I)I", &[Value::Object(pool), Value::Object(mp3), Value::Int(1)]).as_int(), 0);
        let missing = env.heap.allocate_string("nope.ogg").unwrap();
        assert_eq!(call(&mut env, "load", "(Ljava/lang/String;I)I", &[Value::Object(pool), Value::Object(missing), Value::Int(1)]).as_int(), 0);
        assert_eq!(call(&mut env, "play", "(IFFIIF)I", &[Value::Object(pool), Value::Int(999), Value::Float(1.0), Value::Float(1.0), Value::Int(1), Value::Int(0), Value::Float(1.0)]).as_int(), 0);
        let stream = call(&mut env, "play", "(IFFIIF)I", &[Value::Object(pool), Value::Int(sound), Value::Float(1.0), Value::Float(1.0), Value::Int(1), Value::Int(0), Value::Float(1.0)]).as_int();
        assert!(stream > 0);
        let mut out = vec![0i16; 2 * 4410];
        crate::audio_out::pull(&mut out);
        assert!(out.iter().map(|v| (*v as i32).abs()).max().unwrap() > 1000, "the decoded 440 Hz tone reaches the output");
        call(&mut env, "stop", "(I)V", &[Value::Object(pool), Value::Int(stream)]);
        crate::audio_out::pull(&mut out);
        assert!(out.iter().all(|v| *v == 0), "stopped stream is silent");
        call(&mut env, "release", "()V", &[Value::Object(pool)]);
    }

    #[test]
    fn mediaplayer_plays_pauses_seeks_and_loops_an_asset_path() {
        let _g = crate::audio_out::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        crate::audio_out::reset_for_tests();
        let (jni, _assets) = setup();
        let mut heap = ManagedHeap::default();
        let mut env = JniEnv::new(&mut heap);
        let call = |env: &mut JniEnv, name: &str, proto: &str, args: &[Value]| invoke(&jni, env, MEDIA_PLAYER, name, proto, args).unwrap();
        let mp = env.heap.allocate_instance(MEDIA_PLAYER).unwrap();
        call(&mut env, "<init>", "()V", &[Value::Object(mp)]);
        let path = env.heap.allocate_string("sfx/tone.ogg").unwrap();
        call(&mut env, "setDataSource", "(Ljava/lang/String;)V", &[Value::Object(mp), Value::Object(path)]);
        call(&mut env, "prepare", "()V", &[Value::Object(mp)]);
        assert_eq!(call(&mut env, "getDuration", "()I", &[Value::Object(mp)]).unwrap().as_int(), 400);
        assert_eq!(call(&mut env, "isPlaying", "()Z", &[Value::Object(mp)]).unwrap().as_int(), 0);
        call(&mut env, "setLooping", "(Z)V", &[Value::Object(mp), Value::Int(1)]);
        call(&mut env, "start", "()V", &[Value::Object(mp)]);
        assert_eq!(call(&mut env, "isPlaying", "()Z", &[Value::Object(mp)]).unwrap().as_int(), 1);
        let mut out = vec![0i16; 2 * 22_050]; // 0.5 s > clip length: only a looping player is still active
        crate::audio_out::pull(&mut out);
        assert_eq!(call(&mut env, "isPlaying", "()Z", &[Value::Object(mp)]).unwrap().as_int(), 1);
        call(&mut env, "pause", "()V", &[Value::Object(mp)]);
        assert_eq!(call(&mut env, "isPlaying", "()Z", &[Value::Object(mp)]).unwrap().as_int(), 0);
        call(&mut env, "start", "()V", &[Value::Object(mp)]);
        call(&mut env, "seekTo", "(I)V", &[Value::Object(mp), Value::Int(100)]);
        assert_eq!(call(&mut env, "getCurrentPosition", "()I", &[Value::Object(mp)]).unwrap().as_int(), 100);
        call(&mut env, "release", "()V", &[Value::Object(mp)]);
        assert!(invoke(&jni, &mut env, MEDIA_PLAYER, "start", "()V", &[Value::Object(mp)]).is_err(), "released player rejects start");
        let mp3 = env.heap.allocate_string("sfx/song.mp3").unwrap();
        let p2 = env.heap.allocate_instance(MEDIA_PLAYER).unwrap();
        call(&mut env, "<init>", "()V", &[Value::Object(p2)]);
        assert!(invoke(&jni, &mut env, MEDIA_PLAYER, "setDataSource", "(Ljava/lang/String;)V", &[Value::Object(p2), Value::Object(mp3)]).is_err());
    }
}
