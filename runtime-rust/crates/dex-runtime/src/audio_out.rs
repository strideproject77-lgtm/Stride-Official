//! Process-wide PCM output sink: the guest's OpenSL ES players push converted stereo `i16` frames
//! here and the host audio device (Swift AVAudioEngine source node via `stride_runtime_pull_audio`)
//! pulls them. Nothing here claims sound is audible: it is a bounded FIFO.
//!
//! When no host puller has ever attached, consumption is emulated against the wall clock so a guest
//! that waits for its buffer-queue callbacks keeps running at real-time pace instead of stalling.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

pub const OUT_RATE: u32 = 44_100;
const MAX_QUEUED_FRAMES: usize = OUT_RATE as usize * 2;

struct Sink {
    queue: VecDeque<i16>,
    host_attached: bool,
    last_drain: Option<Instant>,
    pushed_frames: u64,
    pulled_frames: u64,
    virtual_frames: u64,
    voices: Vec<Voice>,
    next_voice: u32,
}

/// A playing clip (stereo 44.1 kHz) mixed into the output on every pull / clock drain.
struct Voice {
    id: u32,
    frames: std::sync::Arc<Vec<i16>>, // interleaved stereo
    position: usize,                  // in frames
    gain: [f32; 2],
    looping: bool,
    paused: bool,
}

static SINK: Mutex<Sink> = Mutex::new(Sink {
    queue: VecDeque::new(), host_attached: false, last_drain: None, pushed_frames: 0, pulled_frames: 0, virtual_frames: 0,
    voices: Vec::new(), next_voice: 1,
});

fn sink() -> std::sync::MutexGuard<'static, Sink> { SINK.lock().unwrap_or_else(|p| p.into_inner()) }

/// Converts interleaved mono/stereo samples at `rate_hz` to 44.1 kHz stereo (linear resampling) and
/// queues them with `gain`. Returns false (nothing queued) when the FIFO would overflow.
pub fn push(rate_hz: u32, channels: u32, samples: &[i16], gain: f32) -> bool {
    if rate_hz == 0 || !(1..=2).contains(&channels) { return false; }
    let ch = channels as usize;
    let in_frames = samples.len() / ch;
    if in_frames == 0 { return true; }
    let out_frames = ((in_frames as u64 * OUT_RATE as u64) / rate_hz as u64) as usize;
    let mut s = sink();
    if s.queue.len() / 2 + out_frames > MAX_QUEUED_FRAMES { return false; }
    let frame = |i: usize| -> (f32, f32) {
        let l = samples[i * ch] as f32;
        let r = if ch == 2 { samples[i * ch + 1] as f32 } else { l };
        (l, r)
    };
    for o in 0..out_frames {
        let pos = o as f64 * rate_hz as f64 / OUT_RATE as f64;
        let i0 = (pos.floor() as usize).min(in_frames - 1);
        let i1 = (i0 + 1).min(in_frames - 1);
        let t = (pos - i0 as f64) as f32;
        let (l0, r0) = frame(i0);
        let (l1, r1) = frame(i1);
        let l = ((l0 + (l1 - l0) * t) * gain).clamp(-32768.0, 32767.0) as i16;
        let r = ((r0 + (r1 - r0) * t) * gain).clamp(-32768.0, 32767.0) as i16;
        s.queue.push_back(l);
        s.queue.push_back(r);
    }
    s.pushed_frames += out_frames as u64;
    true
}

/// Frames waiting to be played.
pub fn queued_frames() -> usize { sink().queue.len() / 2 }

/// Total frames queued / consumed since start (consumed includes clock-emulated consumption).
pub fn counters() -> (u64, u64) { let s = sink(); (s.pushed_frames, s.pulled_frames + s.virtual_frames) }

/// Converts a clip to 44.1 kHz interleaved stereo for `voice_start`.
pub fn to_output_format(rate_hz: u32, channels: u32, samples: &[i16]) -> Option<std::sync::Arc<Vec<i16>>> {
    if rate_hz == 0 || !(1..=2).contains(&channels) { return None; }
    let ch = channels as usize;
    let in_frames = samples.len() / ch;
    let out_frames = ((in_frames as u64 * OUT_RATE as u64) / rate_hz as u64) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    for o in 0..out_frames {
        let pos = o as f64 * rate_hz as f64 / OUT_RATE as f64;
        let i0 = (pos.floor() as usize).min(in_frames.saturating_sub(1));
        let i1 = (i0 + 1).min(in_frames.saturating_sub(1));
        let t = (pos - i0 as f64) as f32;
        for c in 0..2usize {
            let k = if ch == 2 { c } else { 0 };
            let a = samples[i0 * ch + k] as f32;
            let b = samples[i1 * ch + k] as f32;
            out.push((a + (b - a) * t) as i16);
        }
    }
    Some(std::sync::Arc::new(out))
}

/// Starts a voice and returns its id. Voices play concurrently and are summed (with saturation)
/// on top of the FIFO.
pub fn voice_start(frames: std::sync::Arc<Vec<i16>>, gain: [f32; 2], looping: bool, start_frame: usize) -> u32 {
    let mut s = sink();
    let id = s.next_voice;
    s.next_voice = s.next_voice.wrapping_add(1).max(1);
    let position = start_frame.min(frames.len() / 2);
    s.voices.push(Voice { id, frames, position, gain, looping, paused: false });
    id
}

pub fn voice_stop(id: u32) { sink().voices.retain(|v| v.id != id); }
pub fn voice_set_paused(id: u32, paused: bool) { if let Some(v) = sink().voices.iter_mut().find(|v| v.id == id) { v.paused = paused; } }
pub fn voice_set_gain(id: u32, gain: [f32; 2]) { if let Some(v) = sink().voices.iter_mut().find(|v| v.id == id) { v.gain = gain; } }
pub fn voice_set_looping(id: u32, looping: bool) { if let Some(v) = sink().voices.iter_mut().find(|v| v.id == id) { v.looping = looping; } }
/// True while the voice has not finished (paused voices stay active).
pub fn voice_active(id: u32) -> bool { sink().voices.iter().any(|v| v.id == id) }
pub fn voice_position(id: u32) -> Option<usize> { sink().voices.iter().find(|v| v.id == id).map(|v| v.position) }
pub fn voice_seek(id: u32, frame: usize) {
    if let Some(v) = sink().voices.iter_mut().find(|v| v.id == id) { v.position = frame.min(v.frames.len() / 2); }
}

/// Adds `frames` of every unpaused voice into `out` (interleaved stereo) and advances them.
fn mix_voices(s: &mut Sink, out: &mut [i16]) {
    let frames = out.len() / 2;
    for voice in s.voices.iter_mut().filter(|v| !v.paused) {
        let total = voice.frames.len() / 2;
        if total == 0 { voice.position = 0; continue; }
        for f in 0..frames {
            if voice.position >= total {
                if voice.looping { voice.position = 0; } else { break; }
            }
            let at = voice.position * 2;
            for c in 0..2 {
                let mixed = out[f * 2 + c] as i32 + (voice.frames[at + c] as f32 * voice.gain[c]) as i32;
                out[f * 2 + c] = mixed.clamp(-32768, 32767) as i16;
            }
            voice.position += 1;
        }
    }
    s.voices.retain(|v| v.looping || v.paused || v.position < v.frames.len() / 2);
}

/// Host pull: fills `out` (interleaved stereo) with queued frames, silence for the rest.
/// Returns the number of real frames copied. The first pull marks the host device as attached.
pub fn pull(out: &mut [i16]) -> usize {
    let mut s = sink();
    s.host_attached = true;
    s.last_drain = None;
    let want = out.len() / 2;
    let have = (s.queue.len() / 2).min(want);
    for slot in out.iter_mut().take(have * 2) { *slot = s.queue.pop_front().unwrap_or(0); }
    for slot in out.iter_mut().skip(have * 2) { *slot = 0; }
    s.pulled_frames += have as u64;
    mix_voices(&mut s, out);
    have
}

/// Emulates the audio clock when no host device pulls. No-op once a host puller attached.
pub fn drain_by_clock() {
    let mut s = sink();
    if s.host_attached { return; }
    let now = Instant::now();
    let previous = s.last_drain.replace(now);
    let Some(previous) = previous else { return };
    let frames = (now.duration_since(previous).as_micros() as u64 * OUT_RATE as u64 / 1_000_000) as usize;
    let drop_frames = frames.min(s.queue.len() / 2);
    s.queue.drain(..drop_frames * 2);
    s.virtual_frames += drop_frames as u64;
    if !s.voices.is_empty() {
        // advance voices by the elapsed audio time (output is discarded: no device is attached)
        let mut scratch = vec![0i16; frames.min(OUT_RATE as usize) * 2];
        mix_voices(&mut s, &mut scratch);
    }
}

#[cfg(test)]
pub fn reset_for_tests() {
    let mut s = sink();
    s.queue.clear();
    s.host_attached = false;
    s.last_drain = None;
    s.pushed_frames = 0;
    s.pulled_frames = 0;
    s.virtual_frames = 0;
    s.voices.clear();
}

#[cfg(test)]
pub static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_mono_to_stereo_output_rate_and_pull_pads_with_silence() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_tests();
        let mono = vec![1000i16; 22_050]; // 0.5 s at 22.05 kHz
        assert!(push(22_050, 1, &mono, 1.0));
        assert_eq!(queued_frames(), 22_050 * 2);
        let mut out = vec![7i16; 20];
        assert_eq!(pull(&mut out), 10);
        assert!(out.iter().all(|s| *s == 1000), "constant input stays constant after resampling");
        let mut rest = vec![7i16; 2 * 44_100];
        let copied = pull(&mut rest);
        assert_eq!(copied, 44_100 - 10);
        assert_eq!(rest[copied * 2], 0);
    }

    #[test]
    fn voices_mix_concurrently_loop_finish_and_obey_pause_gain_seek() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_tests();
        let a = to_output_format(44_100, 1, &[1000; 10]).unwrap();
        let b = to_output_format(44_100, 2, &[200, -200, 200, -200, 200, -200, 200, -200]).unwrap();
        assert_eq!(a.len(), 20);
        let va = voice_start(a, [1.0, 1.0], false, 0);
        let vb = voice_start(b, [0.5, 0.5], true, 0);
        let mut out = [0i16; 16];
        pull(&mut out); // 8 frames
        assert_eq!(&out[0..4], &[1100, 900, 1100, 900]);
        assert!(voice_active(va) && voice_active(vb));
        assert_eq!(voice_position(va), Some(8));
        pull(&mut out); // va ends after 2 more frames, vb loops forever
        assert!(!voice_active(va));
        assert_eq!(&out[0..4], &[1100, 900, 1100, 900]);
        assert_eq!(&out[4..6], &[100, -100]);
        voice_set_paused(vb, true);
        pull(&mut out);
        assert!(out.iter().all(|v| *v == 0));
        voice_set_paused(vb, false);
        voice_set_looping(vb, false);
        voice_seek(vb, 3);
        pull(&mut out);
        assert_eq!(&out[0..2], &[100, -100]);
        assert!(!voice_active(vb), "non-looping voice finishes");
        let vc = voice_start(to_output_format(44_100, 1, &[100; 4]).unwrap(), [1.0, 1.0], false, 0);
        voice_stop(vc);
        assert!(!voice_active(vc));
    }

    #[test]
    fn gain_scales_and_overflow_is_rejected() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_for_tests();
        assert!(push(44_100, 2, &[1000, -1000], 0.5));
        let mut out = [0i16; 2];
        pull(&mut out);
        assert_eq!(out, [500, -500]);
        let big = vec![0i16; 2 * (MAX_QUEUED_FRAMES + 1)];
        assert!(!push(44_100, 2, &big, 1.0));
        assert!(!push(0, 2, &[0, 0], 1.0));
        assert!(!push(44_100, 3, &[0, 0, 0], 1.0));
    }
}
