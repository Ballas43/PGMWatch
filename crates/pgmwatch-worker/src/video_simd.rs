use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use image::{codecs::jpeg::JpegEncoder, ExtendedColorType};
use pgmwatch_core::models::FaultKind;
use std::collections::VecDeque;

pub struct VideoSimdAnalyzer {
    pub width: usize,
    pub height: usize,
    prev_y: Option<Vec<u8>>,
    elapsed_ms: u64,
    frozen_ms: u64,
    black_ms: u64,
    recent_luma_mean: f32,
    pre_black_luma: f32,
    last_non_black_luma: f32,
    fade_down_steps: u8,
    has_seen_non_black: bool,
    black_entry_was_fade: bool,
    recent_blinks_ms: VecDeque<u64>,
    macroblock_ms: u64,
}

#[derive(Debug, Clone)]
pub struct VideoAnalysisResult {
    pub luma_mean: f32,
    pub luma_variance: f32,
    pub frame_mad: f32,
    pub changed_pct: f32,
    pub blockiness_score: f32,
    pub faults: Vec<FaultKind>,
}

impl VideoSimdAnalyzer {
    pub fn new(orientation_vertical: bool) -> Self {
        let (width, height) = if orientation_vertical { (90, 160) } else { (160, 90) };
        Self {
            width,
            height,
            prev_y: None,
            elapsed_ms: 0,
            frozen_ms: 0,
            black_ms: 0,
            recent_luma_mean: 0.0,
            pre_black_luma: 0.0,
            last_non_black_luma: 0.0,
            fade_down_steps: 0,
            has_seen_non_black: false,
            black_entry_was_fade: false,
            recent_blinks_ms: VecDeque::with_capacity(8),
            macroblock_ms: 0,
        }
    }

    pub fn reset(&mut self) {
        self.prev_y = None;
        self.elapsed_ms = 0;
        self.frozen_ms = 0;
        self.black_ms = 0;
        self.recent_luma_mean = 0.0;
        self.pre_black_luma = 0.0;
        self.last_non_black_luma = 0.0;
        self.fade_down_steps = 0;
        self.has_seen_non_black = false;
        self.black_entry_was_fade = false;
        self.recent_blinks_ms.clear();
        self.macroblock_ms = 0;
    }

    pub fn analyze_y_plane(
        &mut self,
        y_plane: &[u8],
        frame_interval_ms: u64,
        avg_qp: f32,
    ) -> VideoAnalysisResult {
        if y_plane.is_empty() {
            return VideoAnalysisResult {
                luma_mean: 0.0,
                luma_variance: 0.0,
                frame_mad: 0.0,
                changed_pct: 0.0,
                blockiness_score: 1.0,
                faults: Vec::new(),
            };
        }
        let expected = self.width * self.height;
        let len = y_plane.len().min(expected);
        let slice = &y_plane[..len];
        let is_first_frame = self.prev_y.is_none();

        // Single-pass integer accumulation for mean, variance (E[X^2] - E[X]^2), MAD, and changed %.
        // Max sum_sq = 14400 * 255^2 ~= 9.36e8 << u64::MAX, so integer variance is exact.
        let mut sum = 0u64;
        let mut sum_sq = 0u64;
        let (frame_mad, changed_pct) = if let Some(ref prev) = self.prev_y {
            let mut mad_acc = 0u64;
            let mut changed = 0usize;
            for (&a, &b) in slice.iter().zip(prev.iter()) {
                let a64 = a as u64;
                sum += a64;
                sum_sq += a64 * a64;
                let d = a.abs_diff(b);
                mad_acc += d as u64;
                if d >= 3 {
                    changed += 1;
                }
            }
            (
                mad_acc as f32 / len as f32,
                (changed as f32 / len as f32) * 100.0,
            )
        } else {
            for &a in slice {
                let a64 = a as u64;
                sum += a64;
                sum_sq += a64 * a64;
            }
            (16.0, 100.0)
        };
        let len_f64 = len as f64;
        let mean_f64 = sum as f64 / len_f64;
        let mean = mean_f64 as f32;
        let variance = ((sum_sq as f64 / len_f64) - mean_f64 * mean_f64).max(0.0) as f32;

        if let Some(ref mut prev) = self.prev_y {
            prev.clear();
            prev.extend_from_slice(slice);
        } else {
            self.prev_y = Some(slice.to_vec());
        }

        let blockiness_score = compute_block_gradient_ratio(slice, self.width, self.height);

        self.elapsed_ms = self.elapsed_ms.saturating_add(frame_interval_ms);
        let mut faults = Vec::new();

        // Fade-slope adaptive VideoBlack & hard-edge persistent VideoBlink:
        // - Hard cut to black (step drop from bright video, or feed starting dead): alert at 2.5s.
        // - Smooth fade / slow dip to black (ramping down into black): extend grace to 5.0s so
        //   editorial 1-3s dip-to-black transitions never false-alarm, while stuck blackouts still alert.
        // - VideoBlink requires abrupt cut from bright video AND >=2 blinks within 15s.
        const HARD_CUT_BLACK_MS: u64 = 2_500;
        const SMOOTH_FADE_BLACK_MS: u64 = 5_000;
        let is_black = mean <= 19.5 && variance <= 4.5;

        if is_black {
            if self.black_ms == 0 {
                self.pre_black_luma = self.recent_luma_mean;
                self.black_entry_was_fade = self.has_seen_non_black
                    && (self.last_non_black_luma <= 38.0
                        || (self.fade_down_steps >= 2 && self.last_non_black_luma <= 55.0));
            }
            // Don't credit up to 2,000ms of startup/reconnect wait on frame 1 to VideoBlack.
            let black_step_ms = if is_first_frame {
                frame_interval_ms.min(250)
            } else {
                frame_interval_ms
            };
            self.black_ms += black_step_ms;
            let threshold_ms = if self.black_entry_was_fade {
                SMOOTH_FADE_BLACK_MS
            } else {
                HARD_CUT_BLACK_MS
            };
            if self.black_ms >= threshold_ms {
                faults.push(FaultKind::VideoBlack);
            }
        } else {
            let was_in_black = self.black_ms > 0;
            if !self.black_entry_was_fade
                && (80..500).contains(&self.black_ms)
                && self.pre_black_luma > 40.0
                && mean > 40.0
            {
                prune_and_push_window(&mut self.recent_blinks_ms, self.elapsed_ms, 15_000);
                if self.recent_blinks_ms.len() >= 2 {
                    faults.push(FaultKind::VideoBlink);
                }
            }
            self.black_ms = 0;
            self.black_entry_was_fade = false;
            if was_in_black {
                self.fade_down_steps = 0;
            } else if self.has_seen_non_black {
                if mean < self.last_non_black_luma - 3.0 {
                    self.fade_down_steps = self.fade_down_steps.saturating_add(1).min(10);
                } else if mean >= self.last_non_black_luma - 1.0 {
                    self.fade_down_steps = 0;
                }
            }
            self.last_non_black_luma = mean;
            self.has_seen_non_black = true;
            self.recent_luma_mean = if self.recent_luma_mean < 1.0 {
                mean
            } else {
                self.recent_luma_mean * 0.65 + mean * 0.35
            };
        }

        // Frozen feed: require non-black frame (black is owned exclusively by VideoBlack so slow
        // dip-to-black transitions never double-fault as frozen), BOTH low global MAD (<0.25) AND
        // <0.4% changed pixels (>=3 luma steps), held for 5.0s (broadcast QC standard).
        if !is_black && frame_mad < 0.25 && changed_pct < 0.4 {
            self.frozen_ms += frame_interval_ms;
            if self.frozen_ms >= 5_000 {
                faults.push(FaultKind::VideoFrozen);
            }
        } else {
            self.frozen_ms = 0;
        }

        // Macroblocking: require active motion AND low bitrate-per-pixel (avg_qp) so neither
        // static VBR scenes (waiting screens, draft UI) nor crisp high-bitrate HUD grid lines
        // can false-alarm.
        let low_bpp_under_motion = avg_qp > 44.0 && frame_mad >= 2.0 && changed_pct >= 2.5;
        let severe_blockiness_under_motion =
            avg_qp > 38.0 && blockiness_score > 3.8 && frame_mad >= 1.5;
        if low_bpp_under_motion || severe_blockiness_under_motion {
            self.macroblock_ms += frame_interval_ms;
            if self.macroblock_ms >= 5_000 {
                faults.push(FaultKind::VideoMacroblocking);
            }
        } else {
            self.macroblock_ms = 0;
        }

        VideoAnalysisResult {
            luma_mean: mean,
            luma_variance: variance,
            frame_mad,
            changed_pct,
            blockiness_score,
            faults,
        }
    }
}

fn compute_block_gradient_ratio(y: &[u8], w: usize, h: usize) -> f32 {
    if w < 16 || h < 16 || y.len() < w * h {
        return 1.0;
    }
    let mut boundary = 0u64;
    let mut boundary_n = 0u64;
    let mut interior = 0u64;
    let mut interior_n = 0u64;

    for row in 0..h {
        let base = row * w;
        for col in 1..w {
            let diff = y[base + col].abs_diff(y[base + col - 1]) as u64;
            if col % 8 == 0 {
                boundary += diff;
                boundary_n += 1;
            } else {
                interior += diff;
                interior_n += 1;
            }
        }
    }
    for row in 1..h {
        let cur_base = row * w;
        let prev_base = (row - 1) * w;
        let is_v_bound = row % 8 == 0;
        for col in 0..w {
            let diff = y[cur_base + col].abs_diff(y[prev_base + col]) as u64;
            if is_v_bound {
                boundary += diff;
                boundary_n += 1;
            } else {
                interior += diff;
                interior_n += 1;
            }
        }
    }

    let b_avg = boundary as f32 / boundary_n.max(1) as f32;
    let i_avg = (interior as f32 / interior_n.max(1) as f32).max(0.5);
    b_avg / i_avg
}

pub(crate) fn prune_and_push_window(deque: &mut VecDeque<u64>, now_ms: u64, window_ms: u64) {
    while let Some(&ts) = deque.front() {
        if now_ms.saturating_sub(ts) > window_ms {
            deque.pop_front();
        } else {
            break;
        }
    }
    deque.push_back(now_ms);
}

/// 2x2 decimate RGB24 thumbnail into studio-swing BT.601 Y plane using fixed-point integer math.
pub fn downsample_rgb_to_y_plane(rgb: &[u8], width: usize, height: usize) -> Vec<u8> {
    let (yw, yh) = (width / 2, height / 2);
    let mut y_plane = vec![16u8; yw * yh];
    if rgb.len() < width * height * 3 {
        return y_plane;
    }
    for row in 0..yh {
        let src_row_base = (row * 2) * width * 3;
        let dst_row_base = row * yw;
        for col in 0..yw {
            let src_idx = src_row_base + (col * 2) * 3;
            let r = rgb[src_idx] as u32;
            let g = rgb[src_idx + 1] as u32;
            let b = rgb[src_idx + 2] as u32;
            // Exact BT.601 studio-swing: (0.257*R + 0.504*G + 0.098*B) + 16
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[dst_row_base + col] = y.clamp(16, 235) as u8;
        }
    }
    y_plane
}

pub fn encode_rgb_jpeg_b64(rgb: &[u8], width: u32, height: u32) -> anyhow::Result<String> {
    let mut out = Vec::with_capacity(16 * 1024);
    let mut enc = JpegEncoder::new_with_quality(&mut out, 74);
    enc.encode(rgb, width, height, ExtendedColorType::Rgb8)?;
    Ok(B64.encode(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_black_and_frozen_detection() {
        // Black frames must trigger VideoBlack (at 2.5s) and NOT double-fault as VideoFrozen.
        let mut simd = VideoSimdAnalyzer::new(false);
        let black = vec![16u8; 160 * 90];
        let mut saw_black = false;
        let mut saw_frozen_on_black = false;
        for _ in 0..12 {
            let res = simd.analyze_y_plane(&black, 500, 20.0);
            if res.faults.contains(&FaultKind::VideoBlack) {
                saw_black = true;
            }
            if res.faults.contains(&FaultKind::VideoFrozen) {
                saw_frozen_on_black = true;
            }
        }
        assert!(saw_black);
        assert!(
            !saw_frozen_on_black,
            "Black frames must not double-fault as VideoFrozen"
        );

        // Non-black frozen image must trigger VideoFrozen at 5.0s (not before).
        let mut simd2 = VideoSimdAnalyzer::new(false);
        let static_frame = vec![120u8; 160 * 90];
        let mut frozen_at_ms = None;
        for tick in 1..=12 {
            let res = simd2.analyze_y_plane(&static_frame, 500, 20.0);
            if res.faults.contains(&FaultKind::VideoFrozen) && frozen_at_ms.is_none() {
                frozen_at_ms = Some(tick * 500);
            }
        }
        // First frame initializes prev_y (MAD=16), then 10 identical 500ms ticks = 5000ms on tick 11.
        assert_eq!(frozen_at_ms, Some(5500));
    }

    #[test]
    fn test_partial_webcam_motion_not_frozen() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let base = vec![100u8; 160 * 90];
        let _ = simd.analyze_y_plane(&base, 250, 20.0);

        // Simulate 92% static UI/background + 8% active facecam region
        for tick in 0..20 {
            let mut frame = base.clone();
            let delta = ((tick % 5) * 6) as u8;
            for row in 20..44 {
                for col in 10..58 {
                    frame[row * 160 + col] = 100u8.saturating_add(delta);
                }
            }
            let res = simd.analyze_y_plane(&frame, 250, 20.0);
            assert!(
                !res.faults.contains(&FaultKind::VideoFrozen),
                "Active facecam region should not trigger VideoFrozen (mad={}, changed={}%)",
                res.frame_mad,
                res.changed_pct
            );
        }
    }

    #[test]
    fn test_static_low_bitrate_vbr_does_not_trigger_macroblocking() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let static_screen = vec![110u8; 160 * 90];
        for _ in 0..30 {
            let res = simd.analyze_y_plane(&static_screen, 250, 48.0);
            assert!(
                !res.faults.contains(&FaultKind::VideoMacroblocking),
                "Static waiting/draft screen with low VBR bitrate must not trigger VideoMacroblocking"
            );
        }
    }

    #[test]
    fn test_video_blink_ignores_single_fade_and_catches_repeated_hard_flicker() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let bright = vec![130u8; 160 * 90];
        let black = vec![16u8; 160 * 90];

        // Warm up on bright video
        for _ in 0..4 {
            let res = simd.analyze_y_plane(&bright, 200, 22.0);
            assert!(!res.faults.contains(&FaultKind::VideoBlink));
        }
        // Single 200ms hard dip-to-black -> below 2-in-15s threshold (could be a single stinger cut)
        let _ = simd.analyze_y_plane(&black, 200, 22.0);
        let res1 = simd.analyze_y_plane(&bright, 200, 22.0);
        assert!(
            !res1.faults.contains(&FaultKind::VideoBlink),
            "Single isolated dip-to-black must not trigger VideoBlink"
        );

        // Second 200ms hard-cut black blink 1s later -> real signal flicker MUST trigger
        for _ in 0..4 {
            let _ = simd.analyze_y_plane(&bright, 200, 22.0);
        }
        let _ = simd.analyze_y_plane(&black, 200, 22.0);
        let res2 = simd.analyze_y_plane(&bright, 200, 22.0);
        assert!(
            res2.faults.contains(&FaultKind::VideoBlink),
            "Repeated hard-cut black blinks within 15s must trigger VideoBlink"
        );
    }

    #[test]
    fn test_slow_dip_to_black_transition_does_not_trigger_video_black() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let frame_luma = |l: u8| vec![l; 160 * 90];

        // Steady bright program
        for _ in 0..4 {
            let res = simd.analyze_y_plane(&frame_luma(120), 250, 20.0);
            assert!(!res.faults.contains(&FaultKind::VideoBlack));
        }
        // Smooth fade-out over 1s
        for l in [88u8, 56, 30] {
            let res = simd.analyze_y_plane(&frame_luma(l), 250, 20.0);
            assert!(!res.faults.contains(&FaultKind::VideoBlack));
        }
        // Hold black for 3.5s (14 * 250ms) -> still inside 5s smooth-fade grace, and must not fire VideoFrozen
        for _ in 0..14 {
            let res = simd.analyze_y_plane(&frame_luma(16), 250, 20.0);
            assert!(
                !res.faults.contains(&FaultKind::VideoBlack),
                "Slow dip-to-black holding 3.5s must not trigger VideoBlack"
            );
            assert!(
                !res.faults.contains(&FaultKind::VideoFrozen),
                "Slow dip-to-black holding 3.5s must not trigger VideoFrozen"
            );
        }
        // Smooth fade back in
        for l in [32u8, 64, 100, 120] {
            let res = simd.analyze_y_plane(&frame_luma(l), 250, 20.0);
            assert!(!res.faults.contains(&FaultKind::VideoBlack));
            assert!(!res.faults.contains(&FaultKind::VideoBlink));
        }
    }

    #[test]
    fn test_stuck_fade_to_black_triggers_at_5s() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let frame_luma = |l: u8| vec![l; 160 * 90];

        for l in [120u8, 120, 80, 45, 28] {
            let _ = simd.analyze_y_plane(&frame_luma(l), 250, 20.0);
        }
        let mut triggered_at_ms = None;
        for tick in 1..=22 {
            let res = simd.analyze_y_plane(&frame_luma(16), 250, 20.0);
            if res.faults.contains(&FaultKind::VideoBlack) && triggered_at_ms.is_none() {
                triggered_at_ms = Some(tick * 250);
            }
        }
        assert_eq!(
            triggered_at_ms,
            Some(5000),
            "Stuck smooth fade-to-black must trigger VideoBlack at 5000ms"
        );
    }

    #[test]
    fn test_hard_cut_to_black_triggers_at_2500ms() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let bright = vec![120u8; 160 * 90];
        let black = vec![16u8; 160 * 90];

        for _ in 0..4 {
            let _ = simd.analyze_y_plane(&bright, 250, 20.0);
        }
        let mut triggered_at_ms = None;
        for tick in 1..=12 {
            let res = simd.analyze_y_plane(&black, 250, 20.0);
            if res.faults.contains(&FaultKind::VideoBlack) && triggered_at_ms.is_none() {
                triggered_at_ms = Some(tick * 250);
            }
        }
        assert_eq!(
            triggered_at_ms,
            Some(2500),
            "Abrupt hard cut to black must trigger VideoBlack at 2500ms"
        );
    }

    #[test]
    fn test_empty_slice_and_first_frame_startup_wait_cap() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let empty_res = simd.analyze_y_plane(&[], 250, 20.0);
        assert!(empty_res.faults.is_empty());

        // Frame 1 arriving after 2000ms startup wait must NOT credit 2000ms to VideoBlack
        let black = vec![16u8; 160 * 90];
        let res1 = simd.analyze_y_plane(&black, 2000, 20.0);
        assert!(!res1.faults.contains(&FaultKind::VideoBlack));
        // Only 250ms credited on frame 1; 500ms more (750ms total) still must not fire
        let res2 = simd.analyze_y_plane(&black, 500, 20.0);
        assert!(!res2.faults.contains(&FaultKind::VideoBlack));
    }

    #[test]
    fn test_stale_fade_down_steps_resets_on_steady_luma() {
        let mut simd = VideoSimdAnalyzer::new(false);
        let frame_luma = |v: u8| vec![v; 160 * 90];
        // Ramp down twice, then hold steady at 50 for several frames
        for l in [70u8, 60, 50, 50, 50, 50] {
            let _ = simd.analyze_y_plane(&frame_luma(l), 250, 20.0);
        }
        // Subsequent hard cut to black must trigger at 2500ms (not misclassified as 5000ms fade)
        let mut triggered_at_ms = None;
        for tick in 1..=12 {
            let res = simd.analyze_y_plane(&frame_luma(16), 250, 20.0);
            if res.faults.contains(&FaultKind::VideoBlack) && triggered_at_ms.is_none() {
                triggered_at_ms = Some(tick * 250);
            }
        }
        assert_eq!(triggered_at_ms, Some(2500));
    }
}
