//! Frame pacing to a constant frame rate.
//!
//! The output has one slot for each frame period: slot `n` starts at
//! `n / fps` seconds on the frame clock. [`FramePacer`] gives each frame a
//! slot, or drops the frame when its slot already has a frame. A producer
//! that is faster than `fps` thus gives at most `fps` frames per second.
//!
//! The pacer puts a frame into the nearest slot. When the nearest slot is
//! the slot of the last frame, but the frame is at least 3/4 of a period
//! after the last frame, the pacer puts it into the next slot. Thus a
//! producer at the same rate as `fps` loses no frames when its phase is
//! near the middle between two slots. The slot is then at most one slot
//! after the nearest slot, so the output does not drift away from the
//! frame clock.

const NS_PER_S: u128 = 1_000_000_000;

/// Gives frames slots of a constant frame rate. See the module text.
#[derive(Debug, Clone)]
pub struct FramePacer {
    fps: u64,
    /// Slot and time of the last frame that got a slot.
    last: Option<(u64, u64)>,
}

impl FramePacer {
    /// A pacer for `fps` frames per second (0 counts as 1).
    pub fn new(fps: u32) -> Self {
        Self {
            fps: u64::from(fps.max(1)),
            last: None,
        }
    }

    pub fn fps(&self) -> u32 {
        self.fps as u32
    }

    /// The nearest slot of time `t_ns`.
    pub fn nearest_slot(&self, t_ns: u64) -> u64 {
        ((u128::from(t_ns) * u128::from(self.fps) + NS_PER_S / 2) / NS_PER_S) as u64
    }

    /// The slot that contains time `t_ns`: the last slot that starts at
    /// or before `t_ns`.
    pub fn slot_at(&self, t_ns: u64) -> u64 {
        (u128::from(t_ns) * u128::from(self.fps) / NS_PER_S) as u64
    }

    /// The start time of `slot` in nanoseconds, rounded up, so that
    /// `slot_at(slot_ns(n))` is `n`.
    pub fn slot_ns(&self, slot: u64) -> u64 {
        (u128::from(slot) * NS_PER_S).div_ceil(u128::from(self.fps)) as u64
    }

    /// The length of one slot in nanoseconds (rounded down).
    pub fn period_ns(&self) -> u64 {
        (NS_PER_S / u128::from(self.fps)) as u64
    }

    /// The slot of the last frame that got a slot.
    pub fn last_slot(&self) -> Option<u64> {
        self.last.map(|(s, _)| s)
    }

    /// The slot for a frame at `pts_ns`, or `None` when the frame must be
    /// dropped (its slot has a frame). A frame that gets a slot becomes the
    /// last frame.
    pub fn accept(&mut self, pts_ns: u64) -> Option<u64> {
        let nearest = self.nearest_slot(pts_ns);
        let slot = match self.last {
            None => nearest,
            Some((last, _)) if nearest > last => nearest,
            // 4 * gap * fps >= 3 * 1 s: the gap is 3/4 of a period or more.
            Some((last, last_pts))
                if nearest == last
                    && u128::from(pts_ns.saturating_sub(last_pts)) * u128::from(self.fps) * 4
                        >= 3 * NS_PER_S =>
            {
                last + 1
            }
            Some(_) => return None,
        };
        self.last = Some((slot, pts_ns));
        Some(slot)
    }

    /// Forget the last frame. The next frame gets its nearest slot.
    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames of a producer at `hz`, from `start_ns`, for `secs` seconds.
    fn kept(fps: u32, hz: f64, start_ns: u64, secs: f64) -> Vec<u64> {
        let mut p = FramePacer::new(fps);
        let n = (hz * secs) as u64;
        (0..n)
            .filter_map(|i| p.accept(start_ns + (i as f64 * 1e9 / hz) as u64))
            .collect()
    }

    fn strictly_increasing(v: &[u64]) -> bool {
        v.windows(2).all(|w| w[0] < w[1])
    }

    #[test]
    fn fast_producer_is_capped_to_fps() {
        for hz in [75.0, 100.0, 120.0, 144.0, 165.0, 240.0] {
            let s = kept(60, hz, 5_000_000_000, 10.0);
            assert!(strictly_increasing(&s), "{hz} Hz");
            // One frame for most slots, never more than one. The 10 s
            // span 601 slots, and the last frame can be one slot ahead.
            assert!((590..=602).contains(&s.len()), "{hz} Hz: {}", s.len());
        }
    }

    #[test]
    fn same_rate_producer_keeps_all_frames_at_any_phase() {
        let period = 1e9 / 60.0;
        for phase in [0.0, 0.25, 0.49, 0.5, 0.51, 0.75, 0.99] {
            let start = 7_000_000_000 + (phase * period) as u64;
            let s = kept(60, 60.0, start, 10.0);
            assert_eq!(s.len(), 600, "phase {phase}");
            assert!(strictly_increasing(&s));
        }
    }

    #[test]
    fn jitter_near_the_slot_middle_loses_no_frame() {
        let mut p = FramePacer::new(60);
        let period = 1e9 / 60.0;
        let mut slots = Vec::new();
        for i in 0..600u64 {
            // Phase 0.5 with +-2 ms jitter.
            let jitter = if i % 2 == 0 { 2e6 } else { -2e6 };
            let t = 9e9 + (i as f64 + 0.5) * period + jitter;
            slots.extend(p.accept(t as u64));
        }
        assert_eq!(slots.len(), 600);
        assert!(strictly_increasing(&slots));
    }

    #[test]
    fn slightly_fast_producer_does_not_drift() {
        let mut p = FramePacer::new(60);
        let start = 3_000_000_000u64;
        let n = (60.5 * 60.0) as u64;
        let mut last = (0, 0);
        for i in 0..n {
            let t = start + (i as f64 * 1e9 / 60.5) as u64;
            if let Some(s) = p.accept(t) {
                last = (s, t);
            }
        }
        // The last slot is at most one slot after the nearest slot.
        assert!(last.0 <= p.nearest_slot(last.1) + 1);
    }

    #[test]
    fn slow_producer_keeps_all_frames() {
        assert_eq!(kept(60, 30.0, 1_000_000_000, 10.0).len(), 300);
        assert_eq!(kept(60, 59.0, 1_000_000_000, 10.0).len(), 590);
    }

    #[test]
    fn slot_times_round_trip() {
        let p = FramePacer::new(60);
        for slot in [0u64, 1, 59, 60, 123_456_789] {
            assert_eq!(p.nearest_slot(p.slot_ns(slot)), slot);
        }
        assert_eq!(p.period_ns(), 16_666_666);
        assert_eq!(p.slot_at(p.slot_ns(61)), 61);
        assert_eq!(p.slot_at(p.slot_ns(61) - 1), 60);
    }
}
