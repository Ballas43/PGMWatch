use ebur128::{EbuR128, Mode};
use pgmwatch_core::models::{AudioTelemetry, FaultKind, Platform};
use std::collections::VecDeque;

pub const CANONICAL_SAMPLE_RATE: u32 = 48_000;
pub const CANONICAL_CHANNELS: u32 = 2;
/// 16x boxcar decimation (48 kHz -> 3 kHz) gives 1.0 Hz resolution over a 1.0-second (3000-sample)
/// Goertzel window, sharp enough to separate exact 50/60/100/120 Hz AC mains hum from musical bass notes.
const HUM_DECIM_FACTOR: usize = 16;
const HUM_SAMPLE_RATE: f32 = (CANONICAL_SAMPLE_RATE as f32) / (HUM_DECIM_FACTOR as f32);
const HUM_WIN_SAMPLES: usize = 3_000;
const HUM_PERSIST_MS: u64 = 5_000;

pub struct AudioDspAnalyzer {
    target_lufs: f32,
    lufs_tolerance: f32,
    ebur: EbuR128,
    hum_hann: Vec<f32>,
    hum_win_buf: Vec<f32>,
    hum_decim_ring: VecDeque<f32>,
    hum_decim_acc: f32,
    hum_decim_cnt: usize,
    master_lufs_history: VecDeque<f32>,
    self_lufs_history: VecDeque<f32>,
    lufs_bad_ms: u64,
    dead_air_ms: u64,
    audio_elapsed_ms: u64,
    micro_dropout_ms: u64,
    micro_dropout_pre_dbfs: f32,
    recent_active_dbfs: f32,
    recent_micro_dropouts_ms: VecDeque<u64>,
    recent_clip_events_ms: VecDeque<u64>,
    missing_channel_ms: u64,
    phase_inv_ms: u64,
    hum_ms: u64,
    hum_sample_ms: u64,
    wrong_bus_ms: u64,
    wrong_bus_sample_ms: u64,
    last_wrong_bus_corr: f32,
    consecutive_clip_samples: u32,
    hum_candidate_hz: Option<f32>,
    hum_ref_dbfs: Option<f32>,
    last_hum_freq: Option<f32>,
    last_hum_peak_db: f32,
    decayed_true_peak_dbtp: f32,
}

impl AudioDspAnalyzer {
    pub fn new(platform: Platform) -> anyhow::Result<Self> {
        let ebur = EbuR128::new(
            CANONICAL_CHANNELS,
            CANONICAL_SAMPLE_RATE,
            Mode::I | Mode::S | Mode::TRUE_PEAK,
        )?;
        let hum_hann: Vec<f32> = (0..HUM_WIN_SAMPLES)
            .map(|i| {
                0.5 * (1.0
                    - ((2.0 * std::f32::consts::PI * i as f32) / (HUM_WIN_SAMPLES as f32 - 1.0))
                        .cos())
            })
            .collect();

        Ok(Self {
            target_lufs: platform.target_lufs(),
            lufs_tolerance: platform.lufs_tolerance(),
            ebur,
            hum_hann,
            hum_win_buf: vec![0.0; HUM_WIN_SAMPLES],
            hum_decim_ring: VecDeque::with_capacity(HUM_WIN_SAMPLES + 64),
            hum_decim_acc: 0.0,
            hum_decim_cnt: 0,
            master_lufs_history: VecDeque::with_capacity(180),
            self_lufs_history: VecDeque::with_capacity(180),
            lufs_bad_ms: 0,
            dead_air_ms: 0,
            audio_elapsed_ms: 0,
            micro_dropout_ms: 0,
            micro_dropout_pre_dbfs: -96.0,
            recent_active_dbfs: -96.0,
            recent_micro_dropouts_ms: VecDeque::with_capacity(8),
            recent_clip_events_ms: VecDeque::with_capacity(8),
            missing_channel_ms: 0,
            phase_inv_ms: 0,
            hum_ms: 0,
            hum_sample_ms: 0,
            wrong_bus_ms: 0,
            wrong_bus_sample_ms: 0,
            last_wrong_bus_corr: 1.0,
            consecutive_clip_samples: 0,
            hum_candidate_hz: None,
            hum_ref_dbfs: None,
            last_hum_freq: None,
            last_hum_peak_db: 0.0,
            decayed_true_peak_dbtp: -96.0,
        })
    }

    /// Update the active target LUFS and tolerance window live without restarting the decoder.
    pub fn set_lufs_target(&mut self, target_lufs: f32, tolerance_lu: f32) {
        if target_lufs.is_finite() {
            self.target_lufs = target_lufs.clamp(-36.0, -5.0);
        }
        if tolerance_lu.is_finite() {
            self.lufs_tolerance = tolerance_lu.clamp(0.5, 10.0);
        }
        self.lufs_bad_ms = 0;
    }

    /// Reset transient audio fault timers, sliding windows, hum buffer, and wrong-bus history
    /// (called on stream reconnect/URL re-resolution so pre-reconnect state never leaks).
    pub fn reset_transient_state(&mut self) {
        self.hum_decim_ring.clear();
        self.hum_decim_acc = 0.0;
        self.hum_decim_cnt = 0;
        self.master_lufs_history.clear();
        self.self_lufs_history.clear();
        self.lufs_bad_ms = 0;
        self.dead_air_ms = 0;
        self.audio_elapsed_ms = 0;
        self.micro_dropout_ms = 0;
        self.micro_dropout_pre_dbfs = -96.0;
        self.recent_active_dbfs = -96.0;
        self.recent_micro_dropouts_ms.clear();
        self.recent_clip_events_ms.clear();
        self.missing_channel_ms = 0;
        self.phase_inv_ms = 0;
        self.hum_ms = 0;
        self.hum_sample_ms = 0;
        self.wrong_bus_ms = 0;
        self.wrong_bus_sample_ms = 0;
        self.last_wrong_bus_corr = 1.0;
        self.consecutive_clip_samples = 0;
        self.hum_candidate_hz = None;
        self.hum_ref_dbfs = None;
        self.last_hum_freq = None;
        self.last_hum_peak_db = 0.0;
        self.decayed_true_peak_dbtp = -96.0;
    }

    /// Reset all audio metrics (integrated LUFS, short-term LUFS, true peak hold, hum, and fault timers).
    pub fn reset_average_lufs(&mut self) {
        if let Ok(fresh) = EbuR128::new(
            CANONICAL_CHANNELS,
            CANONICAL_SAMPLE_RATE,
            Mode::I | Mode::S | Mode::TRUE_PEAK,
        ) {
            self.ebur = fresh;
        }
        self.reset_transient_state();
    }

    /// Analyze interleaved 48 kHz Stereo F32LE frames and return telemetry + triggered faults.
    pub fn process_f32_interleaved(
        &mut self,
        interleaved: &[f32],
        group_master_lufs: Option<f32>,
    ) -> (AudioTelemetry, Vec<FaultKind>) {
        let frame_count = interleaved.len() / 2;
        if frame_count == 0 {
            return (AudioTelemetry::default(), Vec::new());
        }

        let block_ms = ((frame_count as f64 / CANONICAL_SAMPLE_RATE as f64) * 1000.0).round() as u64;
        let _ = self.ebur.add_frames_f32(interleaved);

        let mut left_sq = 0.0f64;
        let mut right_sq = 0.0f64;
        let mut cross_lr = 0.0f64;
        let mut max_consec_clip = 0u32;

        for pair in interleaved.as_chunks::<2>().0 {
            let l = pair[0];
            let r = pair[1];
            left_sq += (l as f64) * (l as f64);
            right_sq += (r as f64) * (r as f64);
            cross_lr += (l as f64) * (r as f64);

            if l.abs() >= 0.9999 || r.abs() >= 0.9999 {
                self.consecutive_clip_samples += 1;
                max_consec_clip = max_consec_clip.max(self.consecutive_clip_samples);
            } else {
                self.consecutive_clip_samples = 0;
            }

            self.hum_decim_acc += 0.5 * (l + r);
            self.hum_decim_cnt += 1;
            if self.hum_decim_cnt == HUM_DECIM_FACTOR {
                if self.hum_decim_ring.len() >= HUM_WIN_SAMPLES {
                    self.hum_decim_ring.pop_front();
                }
                self.hum_decim_ring
                    .push_back(self.hum_decim_acc / (HUM_DECIM_FACTOR as f32));
                self.hum_decim_acc = 0.0;
                self.hum_decim_cnt = 0;
            }
        }

        let n = frame_count as f64;
        let left_rms = (left_sq / n).sqrt();
        let right_rms = (right_sq / n).sqrt();
        let combined_rms = ((left_sq + right_sq) / (2.0 * n)).sqrt();

        let left_rms_dbfs = linear_to_dbfs(left_rms);
        let right_rms_dbfs = linear_to_dbfs(right_rms);
        let combined_dbfs = linear_to_dbfs(combined_rms);

        let phase_correlation = if left_sq > 1e-12 && right_sq > 1e-12 {
            (cross_lr / (left_sq.sqrt() * right_sq.sqrt())).clamp(-1.0, 1.0) as f32
        } else {
            1.0
        };

        let integrated_lufs = sanitize_lufs(self.ebur.loudness_global());
        let short_term_lufs = sanitize_lufs(self.ebur.loudness_shortterm());

        let tp_l = self.ebur.prev_true_peak(0).unwrap_or(0.0);
        let tp_r = self.ebur.prev_true_peak(1).unwrap_or(0.0);
        let instant_true_peak_dbtp = linear_to_dbfs(tp_l.max(tp_r)).clamp(-96.0, 24.0);
        const TRUE_PEAK_DECAY_DB_PER_SEC: f32 = 12.0;
        let block_secs = frame_count as f32 / CANONICAL_SAMPLE_RATE as f32;
        let decay_db = TRUE_PEAK_DECAY_DB_PER_SEC * block_secs;
        self.decayed_true_peak_dbtp =
            instant_true_peak_dbtp.max((self.decayed_true_peak_dbtp - decay_db).max(-96.0));
        let true_peak_dbtp = self.decayed_true_peak_dbtp;

        // Grid-locked 1.0 Hz Goertzel AC mains hum detector (exact 50/60/100/120 Hz)
        // Requires razor-sharp frequency lock, constant amplitude (+-3.5 dB), and 5s persistence
        // so waiting-screen BGM, synth pads, and bass drones never false-alarm.
        if self.hum_decim_ring.len() == HUM_WIN_SAMPLES {
            self.hum_sample_ms += block_ms;
            if self.hum_sample_ms >= 500 {
                let hum_step_ms = self.hum_sample_ms;
                self.hum_sample_ms = 0;
                if let Some((f, peak_db, level_dbfs)) = self.detect_narrowband_hum() {
                    let same_freq = self
                        .hum_candidate_hz
                        .map(|prev| (prev - f).abs() < 1.0)
                        .unwrap_or(true);
                    let stable_level = self
                        .hum_ref_dbfs
                        .map(|prev| (prev - level_dbfs).abs() <= 3.5)
                        .unwrap_or(true);
                    if same_freq && stable_level {
                        self.hum_ms += hum_step_ms;
                        // Slowly track reference level while staying locked
                        self.hum_ref_dbfs = Some(match self.hum_ref_dbfs {
                            Some(prev) => prev * 0.8 + level_dbfs * 0.2,
                            None => level_dbfs,
                        });
                    } else {
                        self.hum_ms = hum_step_ms;
                        self.hum_ref_dbfs = Some(level_dbfs);
                    }
                    self.hum_candidate_hz = Some(f);
                    if self.hum_ms >= HUM_PERSIST_MS {
                        self.last_hum_freq = Some(f);
                        self.last_hum_peak_db = peak_db;
                    } else {
                        self.last_hum_freq = None;
                        self.last_hum_peak_db = 0.0;
                    }
                } else {
                    self.hum_ms = 0;
                    self.hum_candidate_hz = None;
                    self.hum_ref_dbfs = None;
                    self.last_hum_freq = None;
                    self.last_hum_peak_db = 0.0;
                }
            }
        }

        let mut faults = Vec::new();

        // Windowed digital clipping detector:
        // Isolated 1-2ms AAC/Opus inter-sample overshoots (>= -0.1 dBTP) happen on properly limited
        // broadcast masters. Require >=3 clip events within 5s, OR a single severe hard-clip
        // (>= +1.0 dBTP or >=8 consecutive flat-topped full-scale samples).
        let mild_clip = instant_true_peak_dbtp >= -0.1 || max_consec_clip >= 3;
        let severe_clip = instant_true_peak_dbtp >= 1.0 || max_consec_clip >= 8;
        if mild_clip || severe_clip {
            let clip_now_ms = self.audio_elapsed_ms.saturating_add(block_ms);
            crate::video_simd::prune_and_push_window(&mut self.recent_clip_events_ms, clip_now_ms, 5_000);
            if severe_clip || self.recent_clip_events_ms.len() >= 3 {
                faults.push(FaultKind::AudioClipping);
            }
        }

        // Dead air (< -65 dBFS for 5s)
        if combined_dbfs < -65.0 {
            self.dead_air_ms += block_ms;
        } else {
            self.dead_air_ms = 0;
        }
        if self.dead_air_ms >= 5000 {
            faults.push(FaultKind::AudioDeadAir);
        }

        // Hard-edge digital micro-silence / audio dropout detector (10ms sub-windows @ 48 kHz).
        // Distinguishes genuine AAC/SDI digital-zero dropouts from natural musical pauses or scene cuts:
        //  1. True digital silence: sample peak < -88 dBFS (|sample| < 4e-5) for 60..=500ms (>=3 AAC frames)
        //  2. Abrupt hard drop from active program (> -42 dBFS) and abrupt recovery (> -42 dBFS)
        //  3. Requires >=2 dropouts within 15s, OR a single severe >=120ms hard-cut inside loud program (> -32 dBFS)
        const SUB_FRAMES: usize = (CANONICAL_SAMPLE_RATE as usize) / 100; // 480 frames = 10ms
        const SUB_FLOATS: usize = SUB_FRAMES * (CANONICAL_CHANNELS as usize);
        const DIGITAL_ZERO_PEAK: f32 = 0.00004; // -88 dBFS peak
        let mut micro_dropout_fault = false;

        for sub in interleaved.chunks(SUB_FLOATS) {
            if sub.len() < 4 {
                continue;
            }
            let sub_frames = sub.len() / 2;
            let sub_ms = ((sub_frames as u64) * 1000 / u64::from(CANONICAL_SAMPLE_RATE)).max(1);
            self.audio_elapsed_ms += sub_ms;

            let mut peak_abs = 0.0f32;
            let mut sum_sq = 0.0f64;
            for pair in sub.chunks_exact(2) {
                let l = pair[0];
                let r = pair[1];
                peak_abs = peak_abs.max(l.abs()).max(r.abs());
                sum_sq += (l as f64) * (l as f64) + (r as f64) * (r as f64);
            }
            let sub_rms = (sum_sq / (sub_frames as f64 * 2.0)).sqrt();
            let sub_dbfs = linear_to_dbfs(sub_rms);

            if peak_abs < DIGITAL_ZERO_PEAK {
                if self.micro_dropout_ms == 0 {
                    self.micro_dropout_pre_dbfs = self.recent_active_dbfs;
                }
                self.micro_dropout_ms += sub_ms;
            } else {
                if (60..=500).contains(&self.micro_dropout_ms)
                    && self.micro_dropout_pre_dbfs > -42.0
                    && sub_dbfs > -42.0
                {
                    crate::video_simd::prune_and_push_window(
                        &mut self.recent_micro_dropouts_ms,
                        self.audio_elapsed_ms,
                        15_000,
                    );

                    let severe_mid_program = self.micro_dropout_ms >= 120
                        && self.micro_dropout_pre_dbfs > -32.0
                        && sub_dbfs > -32.0;
                    if self.recent_micro_dropouts_ms.len() >= 2 || severe_mid_program {
                        micro_dropout_fault = true;
                    }
                }
                self.micro_dropout_ms = 0;
                // Smooth 50ms pre-drop active level so a natural fade-out decays below -42 dBFS
                // before reaching digital zero, whereas a hard digital cut preserves the loud pre-level.
                self.recent_active_dbfs = self.recent_active_dbfs * 0.7 + sub_dbfs * 0.3;
            }
        }
        if micro_dropout_fault {
            faults.push(FaultKind::AudioMicroSilence);
        }

        // Missing channel check: one side < -60 dBFS while other > -35 dBFS for 3s
        let one_missing = (left_rms_dbfs < -60.0 && right_rms_dbfs > -35.0)
            || (right_rms_dbfs < -60.0 && left_rms_dbfs > -35.0);
        if one_missing {
            self.missing_channel_ms += block_ms;
        } else {
            self.missing_channel_ms = 0;
        }
        if self.missing_channel_ms >= 3000 {
            faults.push(FaultKind::AudioMissingChannel);
        }

        // Phase inversion check: < -0.5 for 4s (rejects wide stereo synth/reverb dips around -0.25
        // while catching genuine flipped-polarity L/R wiring at -0.7..-1.0). Hold timer across brief
        // natural speech pauses (<2s silence) so caster pauses don't endlessly reset detection.
        if combined_dbfs > -50.0 {
            if phase_correlation < -0.5 {
                self.phase_inv_ms += block_ms;
            } else {
                self.phase_inv_ms = 0;
            }
        } else if self.dead_air_ms >= 2_000 {
            self.phase_inv_ms = 0;
        }
        if self.phase_inv_ms >= 4_000 {
            faults.push(FaultKind::AudioPhaseInversion);
        }

        if self.hum_ms >= HUM_PERSIST_MS {
            faults.push(FaultKind::AudioMainsHum);
        }

        // Average (integrated) LUFS target check: target +- tolerance for 10s (ignore during silence)
        if combined_dbfs > -55.0 && integrated_lufs > -60.0 {
            let diff = (integrated_lufs - self.target_lufs).abs();
            if diff > self.lufs_tolerance {
                self.lufs_bad_ms += block_ms;
            } else {
                self.lufs_bad_ms = 0;
            }
            if self.lufs_bad_ms >= 10_000 {
                faults.push(FaultKind::LufsOutOfRange);
            }
        } else {
            self.lufs_bad_ms = 0;
        }

        // Intra-group wrong-bus audio check against Group Master rolling loudness (+/-30s lag tolerance)
        const WRONG_BUS_SAMPLE_MS: u64 = 500;
        const WRONG_BUS_HIST_CAP: usize = 180;
        const WRONG_BUS_WINDOW: usize = 30;
        const WRONG_BUS_MAX_LAG: usize = 60;

        if let Some(master_lufs) = group_master_lufs {
            self.wrong_bus_sample_ms += block_ms;
            if self.wrong_bus_sample_ms >= WRONG_BUS_SAMPLE_MS {
                self.wrong_bus_sample_ms = 0;
                if self.master_lufs_history.len() >= WRONG_BUS_HIST_CAP {
                    self.master_lufs_history.pop_front();
                }
                if self.self_lufs_history.len() >= WRONG_BUS_HIST_CAP {
                    self.self_lufs_history.pop_front();
                }
                self.master_lufs_history.push_back(master_lufs);
                self.self_lufs_history.push_back(short_term_lufs);

                if self.master_lufs_history.len() >= WRONG_BUS_WINDOW
                    && self.self_lufs_history.len() >= WRONG_BUS_WINDOW
                {
                    self.last_wrong_bus_corr = max_lag_pearson_corr(
                        &mut self.master_lufs_history,
                        &mut self.self_lufs_history,
                        WRONG_BUS_WINDOW,
                        WRONG_BUS_MAX_LAG,
                    );
                }
            }

            if self.master_lufs_history.len() >= WRONG_BUS_WINDOW
                && self.self_lufs_history.len() >= WRONG_BUS_WINDOW
            {
                if self.last_wrong_bus_corr < 0.15 {
                    self.wrong_bus_ms += block_ms;
                } else {
                    self.wrong_bus_ms = 0;
                }
                if self.wrong_bus_ms >= 15_000 {
                    faults.push(FaultKind::WrongBusAudio);
                }
            }
        } else {
            self.wrong_bus_ms = 0;
            self.wrong_bus_sample_ms = 0;
            self.last_wrong_bus_corr = 1.0;
            self.master_lufs_history.clear();
            self.self_lufs_history.clear();
        }

        let telemetry = AudioTelemetry {
            integrated_lufs,
            short_term_lufs,
            true_peak_dbtp,
            left_rms_dbfs,
            right_rms_dbfs,
            phase_correlation,
            hum_peak_db: self.last_hum_peak_db,
            hum_freq_hz: self.last_hum_freq,
        };

        (telemetry, faults)
    }

    /// Evaluates exact 50/60/100/120 Hz AC mains grid frequencies with 1.0 Hz Goertzel resolution.
    /// Returns `Some((freq_hz, prominence_db, level_dbfs))` only when a razor-sharp tone is locked
    /// directly onto a mains grid frequency (rejecting nearby musical bass notes like 49/55/61.7/98/123.5 Hz).
    fn detect_narrowband_hum(&mut self) -> Option<(f32, f32, f32)> {
        for (dst, (&sample, &w)) in self
            .hum_win_buf
            .iter_mut()
            .zip(self.hum_decim_ring.iter().zip(self.hum_hann.iter()))
        {
            *dst = sample * w;
        }

        const MAINS_TARGETS: [f32; 4] = [50.0, 60.0, 100.0, 120.0];
        let mut best: Option<(f32, f32, f32)> = None;

        for f0 in MAINS_TARGETS {
            let p0 = goertzel_dbfs(&self.hum_win_buf, f0, HUM_SAMPLE_RATE);
            if p0 < -45.0 {
                continue;
            }
            // Inner +-1.5 Hz selectivity guards: on a 1.0s Hann window, a true grid-locked tone at f0
            // sits >15 dB above f0 +- 1.5 Hz, whereas musical notes (e.g. G1=49, A1=55, B1=61.7 Hz)
            // spill into or dominate the guard bins and are immediately rejected.
            let p_in_lo = goertzel_dbfs(&self.hum_win_buf, f0 - 1.5, HUM_SAMPLE_RATE);
            let p_in_hi = goertzel_dbfs(&self.hum_win_buf, f0 + 1.5, HUM_SAMPLE_RATE);
            if (p0 - p_in_lo) < 10.0 || (p0 - p_in_hi) < 10.0 {
                continue;
            }

            // Outer shoulders (+-3.5 / +-5.0 Hz) measure the local low-frequency noise/music floor.
            let shoulder_avg = 0.25
                * (goertzel_dbfs(&self.hum_win_buf, f0 - 5.0, HUM_SAMPLE_RATE)
                    + goertzel_dbfs(&self.hum_win_buf, f0 - 3.5, HUM_SAMPLE_RATE)
                    + goertzel_dbfs(&self.hum_win_buf, f0 + 3.5, HUM_SAMPLE_RATE)
                    + goertzel_dbfs(&self.hum_win_buf, f0 + 5.0, HUM_SAMPLE_RATE));
            let prom = p0 - shoulder_avg;
            if prom >= 24.0 && best.map(|(_, bp, _)| prom > bp).unwrap_or(true) {
                best = Some((f0, prom, p0));
            }
        }

        best
    }
}

fn goertzel_dbfs(windowed: &[f32], freq_hz: f32, sample_rate: f32) -> f32 {
    let omega = 2.0 * std::f32::consts::PI * freq_hz / sample_rate;
    let cos_w = omega.cos();
    let sin_w = omega.sin();
    let coeff = 2.0 * cos_w;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    for &x in windowed {
        let s0 = x + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let real = s1 - s2 * cos_w;
    let imag = s2 * sin_w;
    let mag = (real * real + imag * imag).sqrt();
    // Normalize by N * 0.5 (Hann coherent gain = 0.5, single-sided sine factor = 2) -> peak amplitude.
    let amp = (4.0 * mag) / (windowed.len().max(1) as f32);
    20.0 * (amp + 1e-9).log10()
}

fn sanitize_lufs(val: Result<f64, ebur128::Error>) -> f32 {
    match val {
        Ok(v) if v.is_finite() => v.clamp(-70.0, 0.0) as f32,
        _ => -70.0,
    }
}

fn linear_to_dbfs(val: f64) -> f32 {
    if !val.is_finite() || val <= 1e-6 {
        -120.0
    } else {
        (20.0 * val.log10()) as f32
    }
}

fn slice_stats(xs: &[f32]) -> Option<(f32, f32)> {
    let n = xs.len() as f32;
    if n < 2.0 {
        return None;
    }
    let mean = xs.iter().sum::<f32>() / n;
    let mut var_sum = 0.0f32;
    for &x in xs {
        let d = x - mean;
        var_sum += d * d;
    }
    let std = (var_sum / n).sqrt();
    // Require >=0.7 dB loudness standard deviation (~2.4 dB peak-to-peak) so flat/heavily-compressed
    // BGM beds or constant crowd noise don't collapse Pearson r to ~0.
    if std < 0.7 {
        return None;
    }
    Some((mean, var_sum))
}

fn pearson_with_stats(a: &[f32], mean_a: f32, da: f32, b: &[f32], mean_b: f32, db: f32) -> f32 {
    let denom = (da * db).sqrt();
    if denom < 1e-6 {
        return 1.0;
    }
    let mut num = 0.0f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        num += (x - mean_a) * (y - mean_b);
    }
    (num / denom).clamp(-1.0, 1.0)
}

fn max_lag_pearson_corr(
    master: &mut VecDeque<f32>,
    self_hist: &mut VecDeque<f32>,
    window: usize,
    max_lag: usize,
) -> f32 {
    let m = master.make_contiguous();
    let s = self_hist.make_contiguous();
    let len = m.len().min(s.len());
    if len < window {
        return 1.0;
    }
    let cur_m = &m[len - window..len];
    let cur_s = &s[len - window..len];
    let (Some((mean_cm, d_cm)), Some((mean_cs, d_cs))) = (slice_stats(cur_m), slice_stats(cur_s))
    else {
        // Current window is flat/compressed on at least one stream -> suppress WrongBusAudio.
        return 1.0;
    };

    let avail_lag = (len - window).min(max_lag);
    let mut best = pearson_with_stats(cur_m, mean_cm, d_cm, cur_s, mean_cs, d_cs);
    for lag in 1..=avail_lag {
        let lag_m = &m[len - window - lag..len - lag];
        if let Some((mean_lm, d_lm)) = slice_stats(lag_m) {
            best = best.max(pearson_with_stats(lag_m, mean_lm, d_lm, cur_s, mean_cs, d_cs));
        }
        let lag_s = &s[len - window - lag..len - lag];
        if let Some((mean_ls, d_ls)) = slice_stats(lag_s) {
            best = best.max(pearson_with_stats(cur_m, mean_cm, d_cm, lag_s, mean_ls, d_ls));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dead_air_and_clipping_detection() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).unwrap();
        let silence = vec![0.0f32; 48_000 * 2]; // 1s chunk
        for _ in 0..5 {
            let (_, faults) = dsp.process_f32_interleaved(&silence, None);
            let _ = faults;
        }
        let (_, faults) = dsp.process_f32_interleaved(&silence, None);
        assert!(faults.contains(&FaultKind::AudioDeadAir));

        let mut clip_buf = vec![0.2f32; 4800 * 2];
        // 8 consecutive full-scale stereo frames (16 floats) = severe hard flat-top clip
        clip_buf[..16].fill(1.0);
        let (_, clip_faults) = dsp.process_f32_interleaved(&clip_buf, None);
        assert!(clip_faults.contains(&FaultKind::AudioClipping));
    }

    #[test]
    fn test_mains_hum_detection() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Twitch).unwrap();
        let mut tone = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let s = 0.15 * (2.0 * std::f32::consts::PI * 50.0 * (i as f32 / 48_000.0)).sin();
            tone.push(s);
            tone.push(s);
        }
        // 5 continuous seconds of constant-amplitude 50.0 Hz hum must trigger AudioMainsHum
        let mut last = (AudioTelemetry::default(), Vec::new());
        for _ in 0..5 {
            last = dsp.process_f32_interleaved(&tone, None);
        }
        let (tel, faults) = last;
        assert!(tel.hum_peak_db >= 24.0, "got {}", tel.hum_peak_db);
        assert_eq!(tel.hum_freq_hz, Some(50.0));
        assert!(faults.contains(&FaultKind::AudioMainsHum));
    }

    #[test]
    fn test_waiting_screen_bgm_bass_drones_do_not_trigger_hum() {
        // Musical bass notes near 50/60/100/120 Hz (G1=49, A1=55, B1=61.74, G2=98, B2=123.47 Hz)
        // sustained for 7 seconds must NEVER false-alarm as AC mains hum.
        for &note_hz in &[49.0f32, 55.0, 61.74, 98.0, 123.47] {
            let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).unwrap();
            let mut tone = Vec::with_capacity(48_000 * 2);
            for i in 0..48_000 {
                let s = 0.25
                    * (2.0 * std::f32::consts::PI * note_hz * (i as f32 / 48_000.0)).sin();
                tone.push(s);
                tone.push(s);
            }
            for _ in 0..7 {
                let (tel, faults) = dsp.process_f32_interleaved(&tone, None);
                assert!(
                    !faults.contains(&FaultKind::AudioMainsHum),
                    "Musical bass note {note_hz} Hz false-flagged AudioMainsHum ({:?})",
                    tel.hum_freq_hz
                );
            }
        }
    }

    #[test]
    fn test_healthy_music_and_speech_do_not_trigger_hum() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).unwrap();
        // Simulated healthy program: speech/music harmonics (165/220/330/440 Hz) + broadband noise, no 50/60 Hz hum
        for block in 0..30 {
            let mut buf = Vec::with_capacity(4800 * 2);
            for i in 0..4800 {
                let t = (block as f32 * 0.1) + (i as f32 / 48_000.0);
                let carrier = 0.35 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                    + 0.25 * (2.0 * std::f32::consts::PI * 330.0 * t).sin()
                    + 0.15 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + 0.12 * (2.0 * std::f32::consts::PI * 165.0 * t).sin();
                let s = carrier * (0.7 + 0.3 * (2.0 * std::f32::consts::PI * 2.5 * t).sin());
                buf.push(s);
                buf.push(s * 0.96);
            }
            let (tel, faults) = dsp.process_f32_interleaved(&buf, None);
            assert!(
                tel.hum_freq_hz.is_none(),
                "Healthy audio false-flagged mains hum: {:?}",
                tel.hum_freq_hz
            );
            assert!(!faults.contains(&FaultKind::AudioMainsHum));
        }
    }

    #[test]
    fn test_transient_low_tone_does_not_trigger_hum() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Twitch).unwrap();
        let mut bass_thump = Vec::with_capacity(4800 * 2);
        for i in 0..4800 {
            let t = i as f32 / 48_000.0;
            let s = 0.25 * (2.0 * std::f32::consts::PI * 55.0 * t).sin();
            bass_thump.push(s);
            bass_thump.push(s);
        }
        // 500ms of sub-bass followed by normal midtone audio must stay clean (< 2000ms persistence gate)
        for _ in 0..5 {
            let (tel, faults) = dsp.process_f32_interleaved(&bass_thump, None);
            assert!(tel.hum_freq_hz.is_none());
            assert!(!faults.contains(&FaultKind::AudioMainsHum));
        }
        let mut clean = Vec::with_capacity(4800 * 2);
        for i in 0..4800 {
            let s = 0.2 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 48_000.0)).sin();
            clean.push(s);
            clean.push(s);
        }
        let (tel, faults) = dsp.process_f32_interleaved(&clean, None);
        assert!(tel.hum_freq_hz.is_none());
        assert!(!faults.contains(&FaultKind::AudioMainsHum));
    }

    #[test]
    fn test_average_lufs_integration_and_reset() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).unwrap();
        let make_sine_1s = |amp: f32| -> Vec<f32> {
            let mut buf = Vec::with_capacity(48_000 * 2);
            for i in 0..48_000 {
                let s = amp * (2.0 * std::f32::consts::PI * 1000.0 * (i as f32 / 48_000.0)).sin();
                buf.push(s);
                buf.push(s);
            }
            buf
        };

        let loud = make_sine_1s(0.5);
        let (t_loud, _) = dsp.process_f32_interleaved(&loud, None);
        assert!(
            t_loud.integrated_lufs > -12.0 && t_loud.integrated_lufs < -4.0,
            "Expected loud integrated average around -6..-9 LUFS, got {}",
            t_loud.integrated_lufs
        );

        dsp.reset_average_lufs();
        // A 100ms silent block (< 400ms gating window) immediately reports reset floor -70.0
        let tiny_silence = vec![0.0f32; 4800 * 2];
        let (t_reset, _) = dsp.process_f32_interleaved(&tiny_silence, None);
        assert_eq!(t_reset.integrated_lufs, -70.0);

        // Feeding quieter post-reset audio converges purely to the quieter level, forgetting pre-reset loud audio
        let quiet = make_sine_1s(0.05);
        let (t_quiet, _) = dsp.process_f32_interleaved(&quiet, None);
        assert!(
            t_quiet.integrated_lufs < t_loud.integrated_lufs - 15.0,
            "Post-reset integrated LUFS ({}) should reflect only quieter audio, vs pre-reset ({})",
            t_quiet.integrated_lufs,
            t_loud.integrated_lufs
        );
    }

    #[test]
    fn test_custom_lufs_target_override() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).unwrap();
        let mut buf = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let s = 0.25 * (2.0 * std::f32::consts::PI * 1000.0 * (i as f32 / 48_000.0)).sin();
            buf.push(s);
            buf.push(s);
        }
        // ~-15 dBFS sine: within default YouTube (-14 +-2.5 LUFS) -> no LUFS alert
        for _ in 0..11 {
            let (_, faults) = dsp.process_f32_interleaved(&buf, None);
            assert!(!faults.contains(&FaultKind::LufsOutOfRange));
        }

        // Tighten custom user target to -23.0 +-2.0 LUFS -> must flag LufsOutOfRange after 10s
        dsp.set_lufs_target(-23.0, 2.0);
        let mut saw_lufs_fault = false;
        for _ in 0..11 {
            let (_, faults) = dsp.process_f32_interleaved(&buf, None);
            if faults.contains(&FaultKind::LufsOutOfRange) {
                saw_lufs_fault = true;
            }
        }
        assert!(saw_lufs_fault, "Expected LufsOutOfRange under custom -23 LUFS target");

        // Updating back near measured loudness immediately resets bad accumulator
        dsp.set_lufs_target(-15.0, 2.5);
        let (_, faults_after) = dsp.process_f32_interleaved(&buf, None);
        assert!(!faults_after.contains(&FaultKind::LufsOutOfRange));

        // Momentary quieter passage that swings short-term LUFS below target must NOT warn
        // while cumulative integrated Avg LUFS remains within tolerance.
        let mut quiet_dip = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let s = 0.05 * (2.0 * std::f32::consts::PI * 1000.0 * (i as f32 / 48_000.0)).sin();
            quiet_dip.push(s);
            quiet_dip.push(s);
        }
        for _ in 0..10 {
            let (tel, faults_dip) = dsp.process_f32_interleaved(&quiet_dip, None);
            if (tel.integrated_lufs - (-15.0)).abs() <= 2.5 {
                assert!(
                    !faults_dip.contains(&FaultKind::LufsOutOfRange),
                    "Integrated Avg LUFS ({}) is in spec; short-term dip ({}) must not trigger warning",
                    tel.integrated_lufs,
                    tel.short_term_lufs
                );
            }
        }
    }

    #[test]
    fn test_wrong_bus_tolerates_encoding_lag_up_to_30s() {
        let mut master = VecDeque::new();
        let mut lagged_same = VecDeque::new();
        // 160 samples at 2 Hz = 80s history; `lagged_same` lags Master by 44 samples (+22s HLS latency).
        for i in 0..160usize {
            let sig = |t: usize| -18.0 + ((t as f32) * 0.35).sin() * 5.0 + ((t as f32) * 0.13).cos() * 2.5;
            master.push_back(sig(i + 44));
            lagged_same.push_back(sig(i));
        }

        let same_corr = max_lag_pearson_corr(&mut master, &mut lagged_same, 30, 60);
        assert!(
            same_corr > 0.90,
            "Expected high correlation despite +22s encoding lag, got {same_corr}"
        );

        // Uncorrelated opposing ramps stay below 0.15 across all +/-30s lags -> WrongBusAudio fires.
        let mut up = VecDeque::new();
        let mut down = VecDeque::new();
        for i in 0..160usize {
            up.push_back(-30.0 + (i as f32) * 0.1);
            down.push_back(-10.0 - (i as f32) * 0.1);
        }
        let opp_corr = max_lag_pearson_corr(&mut up, &mut down, 30, 60);
        assert!(
            opp_corr < 0.15,
            "Expected wrong-bus anti-correlated streams < 0.15, got {opp_corr}"
        );
    }

    #[test]
    fn test_realtime_true_peak_auto_decays_and_does_not_latch_clipping() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).expect("dsp init");
        // 100ms block at 48kHz stereo = 4800 frames
        let mut loud = Vec::with_capacity(4800 * 2);
        for i in 0..4800 {
            let s = (2.0 * std::f32::consts::PI * 1000.0 * (i as f32 / 48_000.0)).sin();
            loud.push(s);
            loud.push(s);
        }
        // Single isolated 0 dBFS overshoot block must NOT trigger (AAC inter-sample overshoot guard);
        // 3 clipping blocks within 5s MUST trigger AudioClipping.
        let (_, faults_1) = dsp.process_f32_interleaved(&loud, None);
        assert!(
            !faults_1.contains(&FaultKind::AudioClipping),
            "Single isolated 0 dBTP block must not false-alarm AudioClipping"
        );
        let (_, _) = dsp.process_f32_interleaved(&loud, None);
        let (tel_loud, faults_loud) = dsp.process_f32_interleaved(&loud, None);
        assert!(
            tel_loud.true_peak_dbtp >= -0.5,
            "Expected instantaneous true peak near 0 dBTP, got {}",
            tel_loud.true_peak_dbtp
        );
        assert!(faults_loud.contains(&FaultKind::AudioClipping));

        // Follow with 1.0s of quiet (-26 dBFS) audio in 100ms blocks:
        // clipping fault must clear immediately and true peak must decay smoothly (~12 dB/s).
        let mut quiet = Vec::with_capacity(4800 * 2);
        for i in 0..4800 {
            let s = 0.05 * (2.0 * std::f32::consts::PI * 1000.0 * (i as f32 / 48_000.0)).sin();
            quiet.push(s);
            quiet.push(s);
        }
        let mut last_tp = tel_loud.true_peak_dbtp;
        for _ in 0..10 {
            let (tel_q, faults_q) = dsp.process_f32_interleaved(&quiet, None);
            assert!(
                !faults_q.contains(&FaultKind::AudioClipping),
                "AudioClipping must not latch after signal drops"
            );
            assert!(
                tel_q.true_peak_dbtp < last_tp,
                "Expected true peak to decay each block ({} -> {})",
                last_tp,
                tel_q.true_peak_dbtp
            );
            last_tp = tel_q.true_peak_dbtp;
        }
        assert!(
            last_tp < -10.0,
            "Expected ~12 dB decay after 1s of quiet audio, got {last_tp}"
        );
    }

    #[test]
    fn test_micro_silence_ignores_natural_fade_pauses_and_catches_hard_digital_dropouts() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).expect("dsp init");
        // 1. Active music (-18 dBFS) -> smooth 250ms fade-out -> 150ms silence -> smooth fade-in
        //    (normal broadcast stinger / scene transition) must NOT trigger AudioMicroSilence.
        let mut block = vec![0.0f32; 4800 * 2];
        for b in 0..5 {
            for i in 0..4800 {
                let t = (b * 4800 + i) as f32 / 48_000.0;
                let s = 0.15 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                block[i * 2] = s;
                block[i * 2 + 1] = s;
            }
            let (_, faults) = dsp.process_f32_interleaved(&block, None);
            assert!(!faults.contains(&FaultKind::AudioMicroSilence));
        }
        // 300ms smooth exponential fade-out down to silence
        for b in 0..3 {
            for i in 0..4800 {
                let idx = b * 4800 + i;
                let env = (1.0 - (idx as f32 / (3.0 * 4800.0))).powi(4);
                let t = idx as f32 / 48_000.0;
                let s = 0.15 * env * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                block[i * 2] = s;
                block[i * 2 + 1] = s;
            }
            let (_, faults) = dsp.process_f32_interleaved(&block, None);
            assert!(!faults.contains(&FaultKind::AudioMicroSilence));
        }
        // 150ms silence + smooth fade-in
        let silence = vec![0.0f32; 4800 * 2];
        let (_, f1) = dsp.process_f32_interleaved(&silence, None);
        assert!(!f1.contains(&FaultKind::AudioMicroSilence));
        for i in 0..4800 {
            let env = (i as f32 / 4800.0).powi(3);
            let s = 0.15 * env * (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 48_000.0)).sin();
            block[i * 2] = s;
            block[i * 2 + 1] = s;
        }
        let (_, f2) = dsp.process_f32_interleaved(&block, None);
        assert!(
            !f2.contains(&FaultKind::AudioMicroSilence),
            "Natural faded scene-cut pause must not trigger AudioMicroSilence"
        );

        // 2. Real hard-edge digital dropout: loud active audio (-16 dBFS) -> instantaneous
        //    150ms of exact digital zero -> instantaneous return to -16 dBFS MUST trigger!
        let mut active = vec![0.0f32; 4800 * 2];
        for i in 0..4800 {
            let s = 0.2 * (2.0 * std::f32::consts::PI * 600.0 * (i as f32 / 48_000.0)).sin();
            active[i * 2] = s;
            active[i * 2 + 1] = s;
        }
        for _ in 0..5 {
            dsp.process_f32_interleaved(&active, None);
        }
        // 200ms exact digital zero
        let (_, f_zero1) = dsp.process_f32_interleaved(&silence, None);
        let (_, f_zero2) = dsp.process_f32_interleaved(&silence, None);
        assert!(!f_zero1.contains(&FaultKind::AudioMicroSilence));
        assert!(!f_zero2.contains(&FaultKind::AudioMicroSilence));
        // Abrupt return to loud active audio -> must fire AudioMicroSilence!
        let (_, f_back) = dsp.process_f32_interleaved(&active, None);
        assert!(
            f_back.contains(&FaultKind::AudioMicroSilence),
            "Abrupt 200ms digital-zero dropout mid-program must trigger AudioMicroSilence"
        );
    }

    #[test]
    fn test_wrong_bus_ignores_flat_compressed_bgm() {
        // Flat BGM oscillating by +-0.3 dB (std < 1.2 dB) with tiny uncorrelated AAC jitter
        // must return 1.0 (inconclusive) instead of collapsing Pearson r to ~0.
        let mut flat_master: VecDeque<f32> = (0..30)
            .map(|i| -14.0 + if i % 2 == 0 { 0.3 } else { -0.3 })
            .collect();
        let mut flat_restream: VecDeque<f32> = (0..30)
            .map(|i| -14.1 + if i % 3 == 0 { 0.25 } else { -0.25 })
            .collect();
        assert_eq!(max_lag_pearson_corr(&mut flat_master, &mut flat_restream, 30, 60), 1.0);

        // Dynamic commentary on two completely different feeds (rising vs falling ramp) preceded
        // by a 30-sample flat intro must NOT be poisoned to 1.0 by the historical flat slice.
        let mut hist_master: VecDeque<f32> = VecDeque::with_capacity(60);
        let mut hist_wrong: VecDeque<f32> = VecDeque::with_capacity(60);
        for _ in 0..30 {
            hist_master.push_back(-24.0);
            hist_wrong.push_back(-9.0);
        }
        for i in 0..30 {
            hist_master.push_back(-24.0 + i as f32 * 0.5);
            hist_wrong.push_back(-9.0 - i as f32 * 0.5);
        }
        let corr = max_lag_pearson_corr(&mut hist_master, &mut hist_wrong, 30, 30);
        assert!(
            corr < 0.15,
            "Historical flat slice must not poison max_lag_pearson_corr to 1.0, got {corr}"
        );
    }

    #[test]
    fn test_phase_inversion_ignores_mild_wide_stereo_and_catches_flipped_polarity() {
        let mut dsp = AudioDspAnalyzer::new(Platform::Youtube).unwrap();
        // Mildly wide stereo (phase correlation ~ -0.3) for 5s must NOT trigger
        let mut wide = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let t = i as f32 / 48_000.0;
            let l = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            let r = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t + 1.88).sin(); // cos(1.88) ≈ -0.30
            wide.push(l);
            wide.push(r);
        }
        for _ in 0..5 {
            let (_, faults) = dsp.process_f32_interleaved(&wide, None);
            assert!(
                !faults.contains(&FaultKind::AudioPhaseInversion),
                "Mild wide stereo (-0.3 correlation) must not trigger AudioPhaseInversion"
            );
        }

        // True inverted polarity (L = -R, correlation = -1.0) with a brief 0.5s speech pause in
        // the middle MUST still accumulate to 4s and trigger AudioPhaseInversion.
        let mut inverted = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let s = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 48_000.0)).sin();
            inverted.push(s);
            inverted.push(-s);
        }
        let brief_pause = vec![0.0f32; 24_000 * 2]; // 0.5s silence
        let _ = dsp.process_f32_interleaved(&inverted, None);
        let _ = dsp.process_f32_interleaved(&inverted, None);
        let _ = dsp.process_f32_interleaved(&brief_pause, None);
        let _ = dsp.process_f32_interleaved(&inverted, None);
        let (_, faults) = dsp.process_f32_interleaved(&inverted, None);
        assert!(
            faults.contains(&FaultKind::AudioPhaseInversion),
            "True inverted polarity across brief speech pause must trigger AudioPhaseInversion"
        );
    }
}
