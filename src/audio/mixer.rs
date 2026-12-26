//! Pure-Rust zero-bloat 48 kHz stereo audio mixer with resampling,
//! RMS microphone noise gate, peak dBFS metering, and soft-clip limiting.

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const AAC_FRAME_SAMPLES: usize = 1024; // 1024 stereo samples = 21.333 ms @ 48 kHz

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmSampleFormat {
    Float32,
    Int16,
    Int24,
    Int32,
}

/// Decode raw little-endian PCM bytes into normalized `f32` samples in `[-1.0, 1.0]`.
pub fn decode_pcm_bytes(bytes: &[u8], fmt: PcmSampleFormat, out: &mut Vec<f32>) {
    match fmt {
        PcmSampleFormat::Float32 => {
            for chunk in bytes.chunks_exact(4) {
                let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                out.push(v);
            }
        }
        PcmSampleFormat::Int16 => {
            for chunk in bytes.chunks_exact(2) {
                let v = i16::from_le_bytes([chunk[0], chunk[1]]);
                out.push(v as f32 / 32_768.0);
            }
        }
        PcmSampleFormat::Int24 => {
            for chunk in bytes.chunks_exact(3) {
                // Sign-extend 24-bit signed little-endian integer into i32
                let raw = (chunk[0] as u32) | ((chunk[1] as u32) << 8) | ((chunk[2] as u32) << 16);
                let signed = ((raw << 8) as i32) >> 8;
                out.push(signed as f32 / 8_388_608.0);
            }
        }
        PcmSampleFormat::Int32 => {
            for chunk in bytes.chunks_exact(4) {
                let v = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                out.push(v as f32 / 2_147_483_648.0);
            }
        }
    }
}

/// Linear resampler converting interleaved `in_channels` float PCM at `in_rate`
/// into interleaved stereo (2 ch) float PCM at 48 kHz.
pub fn resample_to_48k_stereo(
    input: &[f32],
    in_channels: usize,
    in_rate: u32,
    out: &mut Vec<f32>,
) {
    if input.is_empty() || in_channels == 0 || in_rate == 0 {
        return;
    }

    let in_frames = input.len() / in_channels;
    if in_frames == 0 {
        return;
    }

    if in_rate == TARGET_SAMPLE_RATE && in_channels == 2 {
        out.extend_from_slice(&input[..in_frames * 2]);
        return;
    }

    let ratio = in_rate as f64 / TARGET_SAMPLE_RATE as f64;
    let out_frames = ((in_frames as f64) / ratio).round() as usize;
    out.reserve(out_frames * 2);

    for i in 0..out_frames {
        let src_pos = (i as f64) * ratio;
        let idx0 = (src_pos.floor() as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = (src_pos - idx0 as f64) as f32;

        let (l0, r0) = sample_stereo(input, in_channels, idx0);
        let (l1, r1) = sample_stereo(input, in_channels, idx1);

        out.push(l0 + (l1 - l0) * frac);
        out.push(r0 + (r1 - r0) * frac);
    }
}

#[inline]
fn sample_stereo(buf: &[f32], channels: usize, frame: usize) -> (f32, f32) {
    let base = frame * channels;
    if channels == 1 {
        let v = buf[base];
        (v, v)
    } else {
        (buf[base], buf[base + 1])
    }
}

/// Convert linear peak amplitude [0.0..1.0+] into dBFS [-100.0..0.0].
#[inline]
pub fn linear_to_dbfs(peak: f32) -> f32 {
    if peak <= 1e-5 {
        -100.0
    } else {
        (20.0 * peak.log10()).clamp(-100.0, 0.0)
    }
}

/// Smooth soft-clip limiter so loud game explosions + mic never harshly distort.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    if x > 0.95 {
        0.95 + 0.05 * ((x - 0.95) / 0.05).tanh()
    } else if x < -0.95 {
        -0.95 + 0.05 * ((x + 0.95) / 0.05).tanh()
    } else {
        x
    }
}

pub struct AudioMixer {
    mic_gate_gain: f32,
}

impl Default for AudioMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioMixer {
    pub fn new() -> Self {
        Self { mic_gate_gain: 0.0 }
    }

    /// Mix one 1024-sample stereo frame (`2048` floats each) of game + mic audio
    /// into interleaved `i16` PCM ready for the AAC-LC encoder.
    /// Returns `(game_peak_dbfs, mic_peak_dbfs)`.
    #[allow(clippy::too_many_arguments)]
    pub fn mix_frame_to_i16(
        &mut self,
        game_stereo: &[f32],
        mic_stereo: &[f32],
        game_vol: f32,
        game_muted: bool,
        mic_vol: f32,
        mic_muted: bool,
        mic_gate_db: f32,
        out_i16: &mut Vec<i16>,
    ) -> (f32, f32) {
        let samples = AAC_FRAME_SAMPLES * 2;
        out_i16.clear();
        out_i16.reserve(samples);

        // 1. Compute mic RMS for smooth noise gate
        let mut mic_sq_sum = 0.0f32;
        let mut mic_raw_peak = 0.0f32;
        if !mic_muted && !mic_stereo.is_empty() {
            let n = mic_stereo.len().min(samples);
            for &s in &mic_stereo[..n] {
                let v = s * mic_vol;
                mic_sq_sum += v * v;
                mic_raw_peak = mic_raw_peak.max(v.abs());
            }
            let rms = (mic_sq_sum / n as f32).sqrt();
            let rms_db = linear_to_dbfs(rms);
            let target_gate = if rms_db >= mic_gate_db { 1.0 } else { 0.0 };
            // Fast attack (0.4), smooth release (0.12) per 21ms frame
            let coeff = if target_gate > self.mic_gate_gain { 0.4 } else { 0.12 };
            self.mic_gate_gain += (target_gate - self.mic_gate_gain) * coeff;
        } else {
            self.mic_gate_gain = 0.0;
        }

        let mut game_peak = 0.0f32;
        let mut mic_peak = 0.0f32;

        for i in 0..samples {
            let g = if game_muted {
                0.0
            } else {
                game_stereo.get(i).copied().unwrap_or(0.0) * game_vol
            };
            game_peak = game_peak.max(g.abs());

            let m = if mic_muted {
                0.0
            } else {
                mic_stereo.get(i).copied().unwrap_or(0.0) * mic_vol * self.mic_gate_gain
            };
            mic_peak = mic_peak.max(m.abs());

            let mixed = soft_clip(g + m);
            let s16 = (mixed * 32767.0).clamp(-32768.0, 32767.0) as i16;
            out_i16.push(s16);
        }

        (linear_to_dbfs(game_peak), linear_to_dbfs(mic_peak))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_44100_mono_to_48000_stereo() {
        let input = vec![0.5f32; 441]; // 10ms mono @ 44.1kHz
        let mut out = Vec::new();
        resample_to_48k_stereo(&input, 1, 44_100, &mut out);
        // ~480 stereo frames = 960 floats
        assert!((out.len() as isize - 960).abs() <= 4);
        assert!((out[0] - 0.5).abs() < 1e-4);
        assert!((out[1] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn mixer_applies_mute_and_soft_clip() {
        let mut mixer = AudioMixer::new();
        let game = vec![0.8f32; AAC_FRAME_SAMPLES * 2];
        let mic = vec![0.8f32; AAC_FRAME_SAMPLES * 2];
        let mut out = Vec::new();

        // Warm up noise gate
        for _ in 0..10 {
            mixer.mix_frame_to_i16(&game, &mic, 1.0, false, 1.0, false, -60.0, &mut out);
        }
        assert_eq!(out.len(), AAC_FRAME_SAMPLES * 2);
        // Should soft-clip cleanly without wrapping/overflow
        assert!(out[0] > 30_000);

        // Mute both -> silence
        let (gdb, mdb) = mixer.mix_frame_to_i16(&game, &mic, 1.0, true, 1.0, true, -60.0, &mut out);
        assert_eq!(gdb, -100.0);
        assert_eq!(mdb, -100.0);
        assert!(out.iter().all(|&s| s == 0));
    }

    #[test]
    fn decodes_all_pcm_sample_formats() {
        let mut out = Vec::new();

        // Float32
        let mut f32_bytes = Vec::new();
        f32_bytes.extend_from_slice(&0.5f32.to_le_bytes());
        f32_bytes.extend_from_slice(&(-0.25f32).to_le_bytes());
        decode_pcm_bytes(&f32_bytes, PcmSampleFormat::Float32, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.25).abs() < 1e-6);

        // Int16
        out.clear();
        let mut i16_bytes = Vec::new();
        i16_bytes.extend_from_slice(&16_384i16.to_le_bytes());
        i16_bytes.extend_from_slice(&(-32_768i16).to_le_bytes());
        decode_pcm_bytes(&i16_bytes, PcmSampleFormat::Int16, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] + 1.0).abs() < 1e-5);

        // Int24 (+0.5 = 4_194_304 = 0x400000, -1.0 = -8_388_608 = 0x800000)
        out.clear();
        let i24_bytes = [0x00, 0x00, 0x40, 0x00, 0x00, 0x80];
        decode_pcm_bytes(&i24_bytes, PcmSampleFormat::Int24, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 1.0).abs() < 1e-6);

        // Int32
        out.clear();
        let mut i32_bytes = Vec::new();
        i32_bytes.extend_from_slice(&1_073_741_824i32.to_le_bytes());
        i32_bytes.extend_from_slice(&i32::MIN.to_le_bytes());
        decode_pcm_bytes(&i32_bytes, PcmSampleFormat::Int32, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 1.0).abs() < 1e-6);
    }
}
