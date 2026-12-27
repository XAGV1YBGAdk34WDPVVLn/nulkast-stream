//! OBS-style AIMD (Additive Increase / Multiplicative Decrease) live adaptive
//! bitrate controller that reacts to RTMP send-queue pressure before frames drop.

pub struct DynamicBitrateController {
    min_kbps: u32,
    max_kbps: u32,
    current_kbps: u32,
    clear_secs: u32,
    cooldown_secs: u32,
}

impl DynamicBitrateController {
    pub fn new(max_kbps: u32) -> Self {
        let min_kbps = 1200.min(max_kbps);
        Self {
            min_kbps,
            max_kbps,
            current_kbps: max_kbps,
            clear_secs: 0,
            cooldown_secs: 0,
        }
    }

    pub fn current_kbps(&self) -> u32 {
        self.current_kbps
    }

    /// Evaluate queue fill once per second.
    /// Returns `Some(new_kbps)` when the encoder bitrate should be reconfigured.
    pub fn tick_1s(&mut self, q_depth: usize, q_cap: usize) -> Option<u32> {
        if self.cooldown_secs > 0 {
            self.cooldown_secs -= 1;
            return None;
        }
        let fill = q_depth as f32 / q_cap.max(1) as f32;
        if fill >= 0.45 {
            self.clear_secs = 0;
            let raw = (self.current_kbps as f32 * 0.70).round() as u32;
            let rounded = ((raw + 25) / 50) * 50;
            let new_kbps = rounded.max(self.min_kbps);
            if new_kbps != self.current_kbps {
                self.current_kbps = new_kbps;
                self.cooldown_secs = 2;
                return Some(new_kbps);
            }
        } else if fill >= 0.20 {
            self.clear_secs = 0;
            let raw = (self.current_kbps as f32 * 0.85).round() as u32;
            let rounded = ((raw + 25) / 50) * 50;
            let new_kbps = rounded.max(self.min_kbps);
            if new_kbps != self.current_kbps {
                self.current_kbps = new_kbps;
                self.cooldown_secs = 2;
                return Some(new_kbps);
            }
        } else if fill <= 0.05 {
            self.clear_secs += 1;
            if self.clear_secs >= 5 && self.current_kbps < self.max_kbps {
                let new_kbps = (self.current_kbps + 250).min(self.max_kbps);
                self.current_kbps = new_kbps;
                self.clear_secs = 2;
                return Some(new_kbps);
            }
        } else {
            self.clear_secs = 0;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abr_cuts_on_congestion_and_respects_floor_and_cooldown() {
        let mut abr = DynamicBitrateController::new(6000);
        // Heavy congestion (>= 45%): 30% cut -> 4200 kbps
        assert_eq!(abr.tick_1s(120, 240), Some(4200));
        // Cooldown suppresses next 2 ticks
        assert_eq!(abr.tick_1s(200, 240), None);
        assert_eq!(abr.tick_1s(200, 240), None);
        // Mild congestion (>= 20%): 15% cut -> 3550 kbps
        assert_eq!(abr.tick_1s(60, 240), Some(3550));
        // Drive down to floor (1200 kbps)
        for _ in 0..30 {
            let _ = abr.tick_1s(240, 240);
        }
        assert_eq!(abr.current_kbps(), 1200);
    }

    #[test]
    fn abr_recovers_additively_after_clear_window_up_to_max() {
        let mut abr = DynamicBitrateController::new(1500);
        assert_eq!(abr.tick_1s(120, 240), Some(1200));
        assert_eq!(abr.tick_1s(0, 240), None); // cooldown
        assert_eq!(abr.tick_1s(0, 240), None); // cooldown
        for _ in 0..4 {
            assert_eq!(abr.tick_1s(0, 240), None);
        }
        assert_eq!(abr.tick_1s(0, 240), Some(1450));
        assert_eq!(abr.tick_1s(0, 240), None);
        assert_eq!(abr.tick_1s(0, 240), None);
        assert_eq!(abr.tick_1s(0, 240), Some(1500));
        assert_eq!(abr.tick_1s(0, 240), None);
    }
}
