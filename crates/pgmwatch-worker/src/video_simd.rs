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
        self.recent_blinks_ms.clear();
        self.macroblock_ms = 0;
    }

    pub fn analyze_y_plane(
        &mut self,
        y_plane: &[u8],
        frame_interval_ms: u64,
        avg_qp: f32,
    ) -> VideoAnalysisResult {
        let expected = self.width * self.height;
        let len = y_plane.len().min(expected).max(1);
        let slice = &y_plane[..len];

        let mut sum = 0u64;
        for &px in slice {
            sum += px as u64;
        }
        let mean = sum as f32 / len as f32;

        let mut var_acc = 0.0f32;
        for &px in slice {
            let d = px as f32 - mean;
            var_acc += d * d;
        }
        let variance = var_acc / len as f32;

        let (frame_mad, changed_pct) = if let Some(ref prev) = self.prev_y {
            let mut mad_acc = 0u64;
            let mut changed = 0usize;
            for (&a, &b) in slice.iter().zip(prev.iter()) {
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
            (16.0, 100.0)
        };
        if let Some(ref mut prev) = self.prev_y {
            prev.clear();
            prev.extend_from_slice(slice);
        } else {
            self.prev_y = Some(slice.to_vec());
        }

        let blockiness_score = compute_block_gradient_ratio(slice, self.width, self.height);

        self.elapsed_ms = self.elapsed_ms.saturating_add(frame_interval_ms);
        let mut faults = Vec::new();

        // Black (>=500ms) & hard-edge persistent Video Blink:
        // Require abrupt cut from bright video (pre_black_luma > 40 and return mean > 40,
        // rejecting smooth fade-to-black scene transitions) AND >=2 blinks within 15s
        // (real SDI/HDMI signal flicker rather than a single stinger dip-to-black).
        if mean <= 19.5 && variance <= 4.5 {
            if self.black_ms == 0 {
                self.pre_black_luma = self.recent_luma_mean;
            }
            self.black_ms += frame_interval_ms;
            if self.black_ms >= 500 {
                faults.push(FaultKind::VideoBlack);
            }
        } else {
            if (80..500).contains(&self.black_ms) && self.pre_black_luma > 40.0 && mean > 40.0 {
                let now_ms = self.elapsed_ms;
                while let Some(&ts) = self.recent_blinks_ms.front() {
                    if now_ms.saturating_sub(ts) > 15_000 {
                        self.recent_blinks_ms.pop_front();
                    } else {
                        break;
                    }
                }
                self.recent_blinks_ms.push_back(now_ms);
                if self.recent_blinks_ms.len() >= 2 {
                    faults.push(FaultKind::VideoBlink);
                }
            }
            self.black_ms = 0;
            self.recent_luma_mean = if self.recent_luma_mean < 1.0 {
                mean
            } else {
                self.recent_luma_mean * 0.65 + mean * 0.35
            };
        }

        // Frozen feed: require BOTH low global MAD (<0.25) AND <0.4% changed pixels (>=3 luma steps)
        // so streams with large static UI + active facecam/HUD (e.g. narrative RPGs) never false-alarm.
        if frame_mad < 0.25 && changed_pct < 0.4 {
            self.frozen_ms += frame_interval_ms;
            if self.frozen_ms >= 3000 {
                faults.push(FaultKind::VideoFrozen);
            }
        } else {
            self.frozen_ms = 0;
        }

        // Macroblocking: gate the bitrate-per-pixel QP proxy and blockiness score with active motion
        // so static/low-motion VBR scenes (waiting screens, draft/ban UI, caster desk) never false-alarm.
        let low_bpp_under_motion = avg_qp > 44.0 && frame_mad >= 2.0 && changed_pct >= 2.5;
        let severe_blockiness_under_motion = blockiness_score > 3.8 && frame_mad >= 1.5;
        if low_bpp_under_motion || severe_blockiness_under_motion {
            self.macroblock_ms += frame_interval_ms;
            if self.macroblock_ms >= 5000 {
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

    let b_avg = boundary as f32 / boundary_n.max(1) as f32;
    let i_avg = (interior as f32 / interior_n.max(1) as f32).max(0.5);
    b_avg / i_avg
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
        let mut simd = VideoSimdAnalyzer::new(false);
        let black = vec![16u8; 160 * 90];
        let mut saw_black = false;
        let mut saw_frozen = false;
        for _ in 0..8 {
            let res = simd.analyze_y_plane(&black, 500, 20.0);
            if res.faults.contains(&FaultKind::VideoBlack) {
                saw_black = true;
            }
            if res.faults.contains(&FaultKind::VideoFrozen) {
                saw_frozen = true;
            }
        }
        assert!(saw_black);
        assert!(saw_frozen);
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
}
