//! Software stereo PCM audio mixer for Stride's audio subsystem (W4).
//!
//! Provides bounded multi-voice mixing with per-voice L/R gain, linear-resampling
//! playback rate, looping, pause/resume/stop, priority stealing, and PCM WAV
//! decoding. Output is interleaved stereo `i16` frames ready to be pulled by a
//! platform audio callback (AVAudioEngine / AudioQueue via `dex-ffi`).
//!
//! Compressed codecs (OGG/MP3/AAC) and OpenSL ES guest object graphs are NOT
//! claimed here; unsupported formats return explicit errors.

use std::collections::HashMap;

pub const DEFAULT_SAMPLE_RATE: u32 = 44_100;
pub const MAX_ACTIVE_VOICES: usize = 32;

/// Decoded interleaved stereo `f32` clip (`[-1.0, 1.0]`).
#[derive(Debug, Clone)]
pub struct PcmClip {
    pub sample_rate: u32,
    /// Interleaved stereo samples `[L0, R0, L1, R1, ...]`.
    pub stereo_frames: Vec<f32>,
}

impl PcmClip {
    pub fn frame_count(&self) -> usize {
        self.stereo_frames.len() / 2
    }

    /// Build a clip from mono or stereo interleaved `i16` samples.
    pub fn from_i16(sample_rate: u32, channels: u16, samples: &[i16]) -> Result<Self, String> {
        if sample_rate == 0 {
            return Err("sample rate must be non-zero".into());
        }
        let scale = 1.0 / 32768.0;
        let stereo_frames = match channels {
            1 => {
                let mut out = Vec::with_capacity(samples.len() * 2);
                for &s in samples {
                    let v = (s as f32 * scale).clamp(-1.0, 1.0);
                    out.push(v);
                    out.push(v);
                }
                out
            }
            2 => samples.chunks_exact(2)
                .flat_map(|pair| [
                    (pair[0] as f32 * scale).clamp(-1.0, 1.0),
                    (pair[1] as f32 * scale).clamp(-1.0, 1.0),
                ])
                .collect(),
            other => return Err(format!("unsupported PCM channel count {other} (expected 1 or 2)")),
        };
        Ok(Self { sample_rate, stereo_frames })
    }

    /// Decodes WAV (PCM) or Ogg Vorbis by sniffing the header. MP3/AAC are not decodable yet and
    /// return an explicit error.
    pub fn decode_auto(bytes: &[u8]) -> Result<Self, String> {
        if bytes.starts_with(b"RIFF") {
            Self::decode_wav(bytes)
        } else if bytes.starts_with(b"OggS") {
            let audio = crate::vorbis::decode_ogg(bytes)?;
            if audio.channels > 2 {
                return Err(format!("Vorbis stream has {} channels; only mono/stereo are mixed", audio.channels));
            }
            Self::from_i16(audio.sample_rate, audio.channels, &audio.samples)
        } else if bytes.starts_with(b"ID3") || (bytes.len() > 2 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0) {
            Err("MP3 decoding is not implemented".into())
        } else {
            Err("unrecognized audio container".into())
        }
    }

    /// Parse a standard uncompressed PCM RIFF/WAVE buffer (8-bit unsigned or 16-bit signed).
    pub fn decode_wav(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
            return Err("invalid WAV header: expected RIFF/WAVE".into());
        }
        let mut cursor = 12usize;
        let mut channels = 0u16;
        let mut sample_rate = 0u32;
        let mut bits_per_sample = 0u16;
        let mut audio_format = 0u16;
        let mut data_slice: Option<&[u8]> = None;

        while cursor + 8 <= bytes.len() {
            let chunk_id = &bytes[cursor..cursor + 4];
            let chunk_size = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
            let body_start = cursor + 8;
            let body_end = body_start.checked_add(chunk_size).ok_or("WAV chunk overflow")?;
            if body_end > bytes.len() {
                return Err("truncated WAV chunk".into());
            }
            let body = &bytes[body_start..body_end];
            if chunk_id == b"fmt " && body.len() >= 16 {
                audio_format = u16::from_le_bytes(body[0..2].try_into().unwrap());
                channels = u16::from_le_bytes(body[2..4].try_into().unwrap());
                sample_rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
                bits_per_sample = u16::from_le_bytes(body[14..16].try_into().unwrap());
            } else if chunk_id == b"data" {
                data_slice = Some(body);
            }
            // RIFF chunks are padded to even sizes.
            cursor = body_end + (chunk_size & 1);
        }

        if audio_format != 1 {
            return Err(format!("unsupported WAV format tag {audio_format} (only PCM=1 supported)"));
        }
        let data = data_slice.ok_or("WAV missing data chunk")?;
        match bits_per_sample {
            16 => {
                let samples: Vec<i16> = data.chunks_exact(2)
                    .map(|c| i16::from_le_bytes([c[0], c[1]]))
                    .collect();
                Self::from_i16(sample_rate, channels, &samples)
            }
            8 => {
                let samples: Vec<i16> = data.iter()
                    .map(|&b| ((b as i16) - 128) * 256)
                    .collect();
                Self::from_i16(sample_rate, channels, &samples)
            }
            other => Err(format!("unsupported WAV bit depth {other} (expected 8 or 16)")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MixerVoice {
    pub voice_id: u32,
    pub clip_id: u32,
    pub cursor_frames: f64,
    pub left_gain: f32,
    pub right_gain: f32,
    pub rate: f32,
    pub priority: i32,
    pub loop_count: i32, // 0 = play once, >0 = repeat N more times, -1 = infinite
    pub paused: bool,
    pub finished: bool,
}

/// Real-time-safe software stereo mixer.
#[derive(Debug)]
pub struct AudioMixer {
    output_sample_rate: u32,
    master_gain: f32,
    next_clip_id: u32,
    next_voice_id: u32,
    clips: HashMap<u32, PcmClip>,
    voices: HashMap<u32, MixerVoice>,
}

impl Default for AudioMixer {
    fn default() -> Self {
        Self::new(DEFAULT_SAMPLE_RATE)
    }
}

impl AudioMixer {
    pub fn new(output_sample_rate: u32) -> Self {
        Self {
            output_sample_rate: output_sample_rate.max(8_000),
            master_gain: 1.0,
            next_clip_id: 1,
            next_voice_id: 1,
            clips: HashMap::new(),
            voices: HashMap::new(),
        }
    }

    pub fn set_master_gain(&mut self, gain: f32) {
        self.master_gain = gain.clamp(0.0, 2.0);
    }

    pub fn register_clip(&mut self, clip: PcmClip) -> u32 {
        let id = self.next_clip_id;
        self.next_clip_id += 1;
        self.clips.insert(id, clip);
        id
    }

    pub fn unregister_clip(&mut self, clip_id: u32) -> bool {
        self.voices.retain(|_, v| v.clip_id != clip_id);
        self.clips.remove(&clip_id).is_some()
    }

    pub fn play(
        &mut self,
        clip_id: u32,
        left_gain: f32,
        right_gain: f32,
        priority: i32,
        loop_count: i32,
        rate: f32,
    ) -> Option<u32> {
        let clip = self.clips.get(&clip_id)?;
        if clip.frame_count() == 0 {
            return None;
        }
        if self.voices.len() >= MAX_ACTIVE_VOICES {
            // Steal the lowest-priority voice only if the newcomer is >= priority.
            let victim = self.voices.iter()
                .min_by_key(|(_, v)| v.priority)
                .map(|(id, v)| (*id, v.priority));
            if let Some((vid, vpri)) = victim {
                if priority >= vpri {
                    self.voices.remove(&vid);
                } else {
                    return None;
                }
            }
        }
        let voice_id = self.next_voice_id;
        self.next_voice_id += 1;
        self.voices.insert(voice_id, MixerVoice {
            voice_id,
            clip_id,
            cursor_frames: 0.0,
            left_gain: left_gain.clamp(0.0, 2.0),
            right_gain: right_gain.clamp(0.0, 2.0),
            rate: rate.clamp(0.25, 4.0),
            priority,
            loop_count,
            paused: false,
            finished: false,
        });
        Some(voice_id)
    }

    pub fn set_paused(&mut self, voice_id: u32, paused: bool) {
        if let Some(v) = self.voices.get_mut(&voice_id) {
            v.paused = paused;
        }
    }

    pub fn set_volume(&mut self, voice_id: u32, left: f32, right: f32) {
        if let Some(v) = self.voices.get_mut(&voice_id) {
            v.left_gain = left.clamp(0.0, 2.0);
            v.right_gain = right.clamp(0.0, 2.0);
        }
    }

    pub fn stop(&mut self, voice_id: u32) {
        self.voices.remove(&voice_id);
    }

    pub fn active_voice_count(&self) -> usize {
        self.voices.len()
    }

    /// Mix `frames` interleaved stereo `i16` samples into `out` (`out.len() >= frames * 2`).
    /// Returns the number of stereo frames written.
    pub fn render_i16(&mut self, out: &mut [i16]) -> usize {
        let frames = out.len() / 2;
        if frames == 0 { return 0; }
        let mut accum = vec![0.0f32; frames * 2];

        for voice in self.voices.values_mut() {
            if voice.paused || voice.finished { continue; }
            let Some(clip) = self.clips.get(&voice.clip_id) else {
                voice.finished = true;
                continue;
            };
            let len = clip.frame_count();
            if len == 0 {
                voice.finished = true;
                continue;
            }
            let step = (clip.sample_rate as f64 / self.output_sample_rate as f64) * voice.rate as f64;
            for f in 0..frames {
                let idx = voice.cursor_frames.floor() as usize;
                if idx >= len {
                    if voice.loop_count == -1 {
                        voice.cursor_frames = voice.cursor_frames % len as f64;
                    } else if voice.loop_count > 0 {
                        voice.loop_count -= 1;
                        voice.cursor_frames = voice.cursor_frames % len as f64;
                    } else {
                        voice.finished = true;
                        break;
                    }
                }
                let i0 = voice.cursor_frames.floor() as usize % len;
                let i1 = if i0 + 1 < len {
                    i0 + 1
                } else if voice.loop_count != 0 {
                    0
                } else {
                    i0
                };
                let frac = (voice.cursor_frames - voice.cursor_frames.floor()) as f32;
                let l0 = clip.stereo_frames[i0 * 2];
                let r0 = clip.stereo_frames[i0 * 2 + 1];
                let l1 = clip.stereo_frames[i1 * 2];
                let r1 = clip.stereo_frames[i1 * 2 + 1];
                accum[f * 2] += (l0 + (l1 - l0) * frac) * voice.left_gain;
                accum[f * 2 + 1] += (r0 + (r1 - r0) * frac) * voice.right_gain;
                voice.cursor_frames += step;
                if voice.cursor_frames >= len as f64 && voice.loop_count == 0 {
                    voice.finished = true;
                    break;
                }
            }
        }

        self.voices.retain(|_, v| !v.finished);
        for i in 0..frames * 2 {
            let scaled = (accum[i] * self.master_gain).clamp(-1.0, 1.0);
            out[i] = (scaled * 32767.0).round() as i16;
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_auto_decodes_ogg_vorbis_and_rejects_unsupported_containers() {
        let ogg = std::fs::read(format!("{}/tests/fixtures/audio/music_stereo.ogg", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let clip = PcmClip::decode_auto(&ogg).unwrap();
        assert_eq!(clip.sample_rate, 22050);
        assert_eq!(clip.frame_count(), 13230);
        assert!(PcmClip::decode_auto(b"ID3\x04\0\0\0\0\0\0").unwrap_err().contains("MP3"));
        assert!(PcmClip::decode_auto(b"????").is_err());
    }

    fn make_wav_16bit_mono(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples { out.extend_from_slice(&s.to_le_bytes()); }
        out
    }

    #[test]
    fn decodes_wav_and_mixes_stereo_panning_with_clamping() {
        let wav = make_wav_16bit_mono(44_100, &[16_384, -16_384, 32_767, 0]);
        let clip = PcmClip::decode_wav(&wav).unwrap();
        assert_eq!(clip.frame_count(), 4);

        let mut mixer = AudioMixer::new(44_100);
        let cid = mixer.register_clip(clip);
        // Full left pan on voice 1, full right pan on voice 2.
        mixer.play(cid, 1.0, 0.0, 1, 0, 1.0).unwrap();
        mixer.play(cid, 0.0, 1.0, 1, 0, 1.0).unwrap();

        let mut buf = [0i16; 8];
        assert_eq!(mixer.render_i16(&mut buf), 4);
        assert!((buf[0] - 16_384).abs() <= 2 && (buf[1] - 16_384).abs() <= 2);
        assert!((buf[2] + 16_384).abs() <= 2 && (buf[3] + 16_384).abs() <= 2);
        assert_eq!(mixer.active_voice_count(), 0, "finished non-looping voices must retire");
    }

    #[test]
    fn looping_voice_repeats_and_priority_steals_lowest() {
        let clip = PcmClip::from_i16(44_100, 1, &[10_000, 20_000]).unwrap();
        let mut mixer = AudioMixer::new(44_100);
        let cid = mixer.register_clip(clip);
        let _v = mixer.play(cid, 1.0, 1.0, 0, 1, 1.0).unwrap(); // 1 extra loop = 4 frames total
        let mut out = [0i16; 8];
        mixer.render_i16(&mut out);
        assert!((out[0] - 10_000).abs() <= 2);
        assert!((out[4] - 10_000).abs() <= 2);

        for _ in 0..MAX_ACTIVE_VOICES {
            mixer.play(cid, 0.1, 0.1, 1, -1, 1.0).unwrap();
        }
        assert!(mixer.play(cid, 0.1, 0.1, 0, -1, 1.0).is_none(), "lower priority must not steal");
        assert!(mixer.play(cid, 0.1, 0.1, 5, -1, 1.0).is_some(), "higher priority steals");
        assert_eq!(mixer.active_voice_count(), MAX_ACTIVE_VOICES);
    }

    #[test]
    fn rejects_non_pcm_wav_explicitly() {
        let mut wav = make_wav_16bit_mono(44_100, &[0, 0]);
        wav[20] = 3; // IEEE float format tag (unsupported)
        let err = PcmClip::decode_wav(&wav).unwrap_err();
        assert!(err.contains("format tag 3"), "got: {err}");
    }
}
