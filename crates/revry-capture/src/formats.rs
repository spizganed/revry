//! The DMA-BUF formats and modifiers that the consumer can import.
//!
//! The consumer (for example the encoder) knows which modifiers its GPU
//! can import. The capture offers only these modifiers to the producer.
//! When an import fails, the consumer reports the modifier, and the
//! capture removes it and negotiates again. When no modifier stays, the
//! stream is SHM only.

use crate::frame::drm;

/// The DRM formats that the capture can offer, best first. All are packed
/// 32-bit RGB. The order agrees with `pw_params::OFFERED_FORMATS`.
pub const OFFERED_FOURCCS: [u32; 4] = [drm::XRGB8888, drm::ARGB8888, drm::XBGR8888, drm::ABGR8888];

/// DMA-BUF formats with their modifiers, best first. A format with no
/// modifier gets no DMA-BUF offer. The default value is empty: SHM only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DmaBufFormats {
    formats: Vec<(u32, Vec<u64>)>,
}

impl DmaBufFormats {
    /// Calls `modifiers` for each format in [`OFFERED_FOURCCS`] and keeps
    /// the result. `DRM_FORMAT_MOD_INVALID` and repeated values are removed.
    pub fn query(mut modifiers: impl FnMut(u32) -> Vec<u64>) -> Self {
        let formats = OFFERED_FOURCCS
            .iter()
            .map(|&f| {
                let mut list = Vec::new();
                for m in modifiers(f) {
                    if m != drm::MOD_INVALID && !list.contains(&m) {
                        list.push(m);
                    }
                }
                (f, list)
            })
            .collect();
        Self { formats }
    }

    /// The modifiers of `fourcc`. Empty if the format has no DMA-BUF offer.
    pub fn modifiers(&self, fourcc: u32) -> &[u64] {
        self.formats
            .iter()
            .find(|(f, _)| *f == fourcc)
            .map_or(&[], |(_, m)| m.as_slice())
    }

    /// `true` when no format has a modifier. The stream is then SHM only.
    pub fn is_empty(&self) -> bool {
        self.formats.iter().all(|(_, m)| m.is_empty())
    }

    /// Removes `modifier` from all formats. Returns `true` if it was there.
    pub fn remove(&mut self, modifier: u64) -> bool {
        let mut found = false;
        for (_, list) in &mut self.formats {
            let before = list.len();
            list.retain(|&m| m != modifier);
            found |= list.len() != before;
        }
        found
    }

    /// Removes all modifiers. Returns `true` if one was there.
    pub fn clear(&mut self) -> bool {
        let found = !self.is_empty();
        self.formats.iter_mut().for_each(|(_, m)| m.clear());
        found
    }
}

/// What the stream does after a DMA-BUF import failure report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do: the report is about a buffer from before the last
    /// negotiation, or that negotiation is still running.
    Ignore,
    /// Send the new offer to the producer.
    Update,
    /// The producer ignores the offer. The stream cannot recover.
    Fail,
}

/// The offer and the state of the negotiation. Pure logic of the
/// DMA-BUF fallback; the PipeWire loop runs it.
#[derive(Debug, Clone, Default)]
pub struct Renegotiation {
    offer: DmaBufFormats,
    /// An offer went out and the producer did not answer yet.
    pending: bool,
    /// Modifier of the negotiated format (`None`: an SHM format).
    current: Option<u64>,
}

impl Renegotiation {
    pub fn new(offer: DmaBufFormats) -> Self {
        Self {
            offer,
            pending: false,
            current: None,
        }
    }

    pub fn offer(&self) -> &DmaBufFormats {
        &self.offer
    }

    /// The producer fixed a format. Its modifier is `modifier`.
    pub fn on_format(&mut self, modifier: Option<u64>) {
        self.pending = false;
        self.current = modifier;
    }

    /// The consumer reports a failed import with `modifier` (`None`: any).
    ///
    /// - A modifier that is in the offer is removed: `Update`.
    /// - A report while the last offer waits for an answer, or about a
    ///   format that is not the negotiated one, is `Ignore` (frames of
    ///   the old format are still in flight).
    /// - A report about the negotiated format whose modifier is already
    ///   out of the offer means the producer ignores the offer. The
    ///   first time all modifiers go (`Update`); then `Fail`.
    pub fn on_failure(&mut self, modifier: Option<u64>) -> Step {
        let changed = match modifier {
            Some(m) => self.offer.remove(m),
            None => self.offer.clear(),
        };
        if changed {
            self.pending = true;
            return Step::Update;
        }
        let current_failed = match (self.current, modifier) {
            (Some(c), Some(m)) => c == m,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if self.pending || !current_failed {
            Step::Ignore
        } else if self.offer.is_empty() {
            Step::Fail
        } else {
            self.offer.clear();
            self.pending = true;
            Step::Update
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_drops_invalid_and_repeats() {
        let f = DmaBufFormats::query(|fourcc| {
            if fourcc == drm::XRGB8888 {
                vec![7, drm::MOD_INVALID, 0, 7]
            } else {
                Vec::new()
            }
        });
        assert_eq!(f.modifiers(drm::XRGB8888), &[7, 0]);
        assert!(f.modifiers(drm::ARGB8888).is_empty());
        assert!(f.modifiers(drm::NV12).is_empty());
        assert!(!f.is_empty());
    }

    #[test]
    fn remove_and_clear() {
        let mut f = DmaBufFormats::query(|_| vec![1, 2]);
        assert!(f.remove(1));
        assert!(!f.remove(1));
        for fourcc in OFFERED_FOURCCS {
            assert_eq!(f.modifiers(fourcc), &[2]);
        }
        assert!(f.remove(2));
        assert!(f.is_empty());
        let mut f = DmaBufFormats::query(|_| vec![3]);
        assert!(f.clear());
        assert!(!f.clear());
        assert!(f.is_empty());
        assert!(DmaBufFormats::default().is_empty());
    }

    #[test]
    fn failure_removes_modifier_then_ignores_stale_reports() {
        let mut r = Renegotiation::new(DmaBufFormats::query(|_| vec![1, 2]));
        r.on_format(Some(1));
        assert_eq!(r.on_failure(Some(1)), Step::Update);
        // Frames of the old format are still in flight.
        assert_eq!(r.on_failure(Some(1)), Step::Ignore);
        r.on_format(Some(2));
        // A late report about the old modifier: the stream moved on.
        assert_eq!(r.on_failure(Some(1)), Step::Ignore);
        assert_eq!(r.on_failure(Some(2)), Step::Update);
        r.on_format(None);
        assert!(r.offer().is_empty());
        assert_eq!(r.on_failure(Some(2)), Step::Ignore);
    }

    #[test]
    fn producer_that_ignores_the_offer_gets_shm_then_fails() {
        let mut r = Renegotiation::new(DmaBufFormats::query(|_| vec![1, 2]));
        r.on_format(Some(1));
        assert_eq!(r.on_failure(Some(1)), Step::Update);
        // The producer answers with the removed modifier again.
        r.on_format(Some(1));
        assert_eq!(r.on_failure(Some(1)), Step::Update);
        assert!(r.offer().is_empty());
        r.on_format(Some(1));
        assert_eq!(r.on_failure(Some(1)), Step::Fail);
        assert_eq!(r.on_failure(None), Step::Fail);
    }
}
