//! RAM replay buffer of encoded packets.

use std::collections::VecDeque;
use std::sync::Mutex;

use crate::frame::{EncodedPacket, TIME_BASE_DEN};

/// A copy of the buffer at one moment. Packet data is shared (`Arc`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Packets in decode order. The first packet is a keyframe of the
    /// reference stream.
    pub packets: Vec<EncodedPacket>,
}

impl Snapshot {
    /// Content length in time-base units (microseconds).
    pub fn duration(&self) -> i64 {
        let Some(first) = self.packets.first() else {
            return 0;
        };
        let end = self
            .packets
            .iter()
            .map(|p| p.pts + p.duration)
            .max()
            .unwrap_or(first.pts);
        end - first.pts
    }
}

/// Default byte cap of the buffer (2 GiB). A profile sizes the bitrate for
/// the buffer time, but a busy scene or a high rate control value can run
/// far above it, and the buffer lives in RAM.
pub const DEFAULT_MAX_BYTES: usize = 2 << 30;

#[derive(Debug, Default)]
struct Inner {
    /// Packets of other streams that came before the first keyframe.
    /// The first keyframe takes those that are not older than itself.
    pending: VecDeque<EncodedPacket>,
    packets: VecDeque<EncodedPacket>,
    bytes: usize,
    /// Largest `pts + duration` in the buffer.
    newest_end: i64,
}

/// Ring of encoded packets for the last `buffer_seconds`.
///
/// Packets carry a stream index, so audio tracks share the ring with video.
/// GOP alignment uses keyframes of the reference stream (video).
#[derive(Debug)]
pub struct ReplayBuffer {
    keep: i64,
    max_bytes: usize,
    reference_stream: usize,
    inner: Mutex<Inner>,
}

impl ReplayBuffer {
    /// `reference_stream` is the stream index of the video track. The byte
    /// cap is `DEFAULT_MAX_BYTES`.
    pub fn new(buffer_seconds: u32, reference_stream: usize) -> Self {
        Self::with_max_bytes(buffer_seconds, reference_stream, DEFAULT_MAX_BYTES)
    }

    /// Like `new`, with a byte cap. When the payload is above the cap, the
    /// buffer evicts the oldest GOPs, also when it then holds less than
    /// `buffer_seconds`. It always keeps the newest GOP.
    pub fn with_max_bytes(buffer_seconds: u32, reference_stream: usize, max_bytes: usize) -> Self {
        Self {
            keep: i64::from(buffer_seconds) * i64::from(TIME_BASE_DEN),
            max_bytes,
            reference_stream,
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while the lock is held leaves a valid deque. Keep going.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_ref_key(&self, p: &EncodedPacket) -> bool {
        p.keyframe && p.stream_index == self.reference_stream
    }

    /// Add a packet in decode order, then evict old GOPs.
    ///
    /// An empty buffer starts at a reference keyframe. Packets of other
    /// streams before that keyframe wait. The buffer keeps those that are
    /// not older than the keyframe: a video encoder with delay outputs the
    /// keyframe after the audio of the same time.
    pub fn push(&self, packet: EncodedPacket) {
        let mut g = self.lock();
        if g.packets.is_empty() {
            if !self.is_ref_key(&packet) {
                if packet.stream_index != self.reference_stream {
                    let newest = packet.pts;
                    g.pending.push_back(packet);
                    while g
                        .pending
                        .front()
                        .is_some_and(|p| p.pts + self.keep < newest)
                    {
                        g.pending.pop_front();
                    }
                }
                return;
            }
            let start = packet.pts;
            let held: Vec<EncodedPacket> = g.pending.drain(..).collect();
            Self::append(&mut g, packet);
            for p in held.into_iter().filter(|p| p.pts >= start) {
                Self::append(&mut g, p);
            }
        } else {
            Self::append(&mut g, packet);
        }
        // Drop the oldest GOP while the rest still holds `keep` of content,
        // or while the payload is above the byte cap. The newest GOP stays.
        while let Some(next) = g
            .packets
            .iter()
            .skip(1)
            .position(|p| self.is_ref_key(p))
            .map(|i| i + 1)
        {
            let start = g.packets[next].pts;
            if g.newest_end - start < self.keep && g.bytes <= self.max_bytes {
                break;
            }
            // A video encoder with delay pushes the keyframe after audio
            // of the same time. Other streams thus keep their packets at
            // or after the new start.
            let old: Vec<EncodedPacket> = g.packets.drain(..next).collect();
            let mut kept = Vec::new();
            for p in old {
                if p.stream_index != self.reference_stream && p.pts >= start {
                    kept.push(p);
                } else {
                    g.bytes -= p.data.len();
                }
            }
            // The keyframe stays first. The muxer interleaves by time.
            let key = g.packets.pop_front().expect("keyframe at the front");
            for p in kept.into_iter().rev() {
                g.packets.push_front(p);
            }
            g.packets.push_front(key);
        }
    }

    fn append(g: &mut Inner, packet: EncodedPacket) {
        g.newest_end = g.newest_end.max(packet.pts + packet.duration);
        g.bytes += packet.data.len();
        g.packets.push_back(packet);
    }

    /// Copy the packet list. Data is shared, so this does not copy payloads.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            packets: self.lock().packets.iter().cloned().collect(),
        }
    }

    /// Payload bytes in the buffer.
    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// Packet count.
    pub fn len(&self) -> usize {
        self.lock().packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().packets.is_empty()
    }

    /// Content length in time-base units (microseconds).
    pub fn duration(&self) -> i64 {
        let g = self.lock();
        g.packets.front().map_or(0, |f| g.newest_end - f.pts)
    }

    /// Remove all packets.
    pub fn clear(&self) {
        *self.lock() = Inner::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const FRAME: i64 = 33_333;

    fn pkt(stream: usize, i: i64, key: bool, size: usize) -> EncodedPacket {
        EncodedPacket {
            stream_index: stream,
            data: Arc::from(vec![0u8; size]),
            pts: i * FRAME,
            dts: i * FRAME,
            duration: FRAME,
            keyframe: key,
        }
    }

    /// 30 fps video, GOP of 30 frames (1 s).
    fn fill(buf: &ReplayBuffer, frames: i64) {
        for i in 0..frames {
            buf.push(pkt(0, i, i % 30 == 0, 100));
        }
    }

    #[test]
    fn eviction_keeps_keyframe_start() {
        let buf = ReplayBuffer::new(2, 0);
        fill(&buf, 30 * 10 + 7);
        let s = buf.snapshot();
        assert!(s.packets[0].keyframe);
        assert_eq!(s.packets[0].pts % (30 * FRAME), 0);
    }

    #[test]
    fn duration_bound() {
        let buf = ReplayBuffer::new(2, 0);
        for n in [60, 61, 89, 90, 91, 300, 317] {
            buf.clear();
            fill(&buf, n);
            let d = buf.duration();
            let expect_full = n * FRAME >= 2 * i64::from(TIME_BASE_DEN);
            if expect_full {
                assert!(d >= 2 * i64::from(TIME_BASE_DEN), "n={n} d={d}");
            }
            // At most `keep` plus one GOP.
            assert!(d < 3 * i64::from(TIME_BASE_DEN) + FRAME, "n={n} d={d}");
            assert_eq!(buf.bytes(), buf.len() * 100);
        }
    }

    #[test]
    fn empty_buffer_waits_for_keyframe() {
        let buf = ReplayBuffer::new(2, 0);
        buf.push(pkt(1, 0, true, 10)); // audio first
        buf.push(pkt(0, 1, false, 10));
        assert!(buf.is_empty());
        buf.push(pkt(0, 2, true, 10));
        buf.push(pkt(1, 2, true, 10));
        assert_eq!(buf.len(), 2);
    }

    #[test]
    fn audio_before_the_first_keyframe_stays_when_not_older() {
        let buf = ReplayBuffer::new(5, 0);
        // The video encoder delays by 3 frames: audio of frames 0..=3 comes
        // before the keyframe of frame 2.
        for i in 0..4 {
            buf.push(pkt(1, i, true, 10));
        }
        buf.push(pkt(0, 1, false, 10)); // a video delta frame never waits
        buf.push(pkt(0, 2, true, 100));
        buf.push(pkt(0, 3, false, 100));
        let s = buf.snapshot();
        assert_eq!(s.packets[0].stream_index, 0);
        assert!(s.packets[0].keyframe);
        let audio: Vec<i64> = s
            .packets
            .iter()
            .filter(|p| p.stream_index == 1)
            .map(|p| p.pts / FRAME)
            .collect();
        assert_eq!(audio, vec![2, 3]);
        assert_eq!(buf.bytes(), 100 + 100 + 10 + 10);
    }

    #[test]
    fn packets_before_the_first_keyframe_are_bounded() {
        let buf = ReplayBuffer::new(1, 0);
        for i in 0..1000 {
            buf.push(pkt(1, i, true, 10));
        }
        assert!(buf.lock().pending.len() < 40);
    }

    #[test]
    fn byte_cap_evicts_whole_gops_and_keeps_one() {
        // 10 s would fit in time, but each GOP has 3000 B and the cap 7000 B.
        let buf = ReplayBuffer::with_max_bytes(10, 0, 7000);
        fill(&buf, 30 * 6 + 1);
        let s = buf.snapshot();
        assert!(buf.bytes() <= 7000, "{}", buf.bytes());
        assert!(s.packets[0].keyframe);
        assert_eq!(s.packets[0].pts % (30 * FRAME), 0);
        assert!(buf.len() > 30);
        // A cap below one GOP keeps the newest GOP.
        let buf = ReplayBuffer::with_max_bytes(10, 0, 10);
        fill(&buf, 30 * 3 + 5);
        let s = buf.snapshot();
        assert!(s.packets[0].keyframe);
        assert_eq!(s.packets[0].pts, 30 * 3 * FRAME);
        assert_eq!(buf.len(), 5);
    }

    #[test]
    fn audio_packets_evict_with_their_gop() {
        let buf = ReplayBuffer::new(1, 0);
        for i in 0..300 {
            buf.push(pkt(0, i, i % 30 == 0, 100));
            buf.push(pkt(1, i, true, 10));
        }
        let s = buf.snapshot();
        assert_eq!(s.packets[0].stream_index, 0);
        assert!(s.packets[0].keyframe);
        let first = s.packets[0].pts;
        assert!(s.packets.iter().all(|p| p.pts >= first));
    }

    #[test]
    fn audio_before_delayed_keyframe_stays() {
        let buf = ReplayBuffer::new(1, 0);
        // Video packets come out 5 frames after the audio of the same time.
        for i in 0..300 {
            buf.push(pkt(1, i + 5, true, 10));
            buf.push(pkt(0, i, i % 30 == 0, 100));
        }
        let s = buf.snapshot();
        assert_eq!(s.packets[0].stream_index, 0);
        assert!(s.packets[0].keyframe);
        let start = s.packets[0].pts;
        let first_audio = s.packets.iter().find(|p| p.stream_index == 1).unwrap().pts;
        assert_eq!(first_audio, start);
        assert!(s.packets.iter().all(|p| p.pts >= start));
        let bytes: usize = s.packets.iter().map(|p| p.data.len()).sum();
        assert_eq!(buf.bytes(), bytes);
    }

    #[test]
    fn snapshot_independent_of_later_pushes() {
        let buf = ReplayBuffer::new(1, 0);
        fill(&buf, 45);
        let s = buf.snapshot();
        let before = s.clone();
        fill(&buf, 300);
        buf.clear();
        assert_eq!(s, before);
        assert!(Arc::strong_count(&s.packets[0].data) >= 1);
        assert!(s.duration() > 0);
    }
}
