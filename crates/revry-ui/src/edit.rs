//! Editor rules without UI: the trim range, handle picking, keyframe snap,
//! the size estimate, the Save rules, the output name and the error text.
//! The stage uses them; unit tests cover them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use revry_encode::{ExportOptions, TrackEdit};

/// Gain range of the volume slider: 0 to 200 %.
pub const MAX_GAIN: f32 = 2.0;
/// Bitrate that the estimate uses for an audio track whose file does not
/// say (the daemon writes Opus at 128 kbit/s).
pub const FALLBACK_AUDIO_BPS: u64 = 128_000;

/// The In and Out points. `In <= Out <= duration` always.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trim {
    duration: Duration,
    start: Duration,
    end: Duration,
}

/// A trim handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    In,
    Out,
}

impl Trim {
    /// The whole clip.
    pub fn new(duration: Duration) -> Self {
        Self {
            duration,
            start: Duration::ZERO,
            end: duration,
        }
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }

    pub fn start(&self) -> Duration {
        self.start
    }

    pub fn end(&self) -> Duration {
        self.end
    }

    /// Output length.
    pub fn length(&self) -> Duration {
        self.end - self.start
    }

    /// True if the range is the whole clip.
    pub fn is_full(&self) -> bool {
        self.start.is_zero() && self.end == self.duration
    }

    /// Set In. It stops at Out.
    pub fn set_start(&mut self, t: Duration) {
        self.start = t.min(self.end);
    }

    /// Set Out. It stops at In and at the clip end.
    pub fn set_end(&mut self, t: Duration) {
        self.end = t.min(self.duration).max(self.start);
    }

    /// The I key: In at `t`. An In at or after Out moves Out to the clip
    /// end first, so the range is never empty.
    pub fn mark_in(&mut self, t: Duration) {
        if t >= self.end {
            self.end = self.duration;
        }
        self.set_start(t);
    }

    /// The O key: Out at `t`. An Out at or before In moves In to 0 first.
    pub fn mark_out(&mut self, t: Duration) {
        if t <= self.start {
            self.start = Duration::ZERO;
        }
        self.set_end(t);
    }

    pub fn set(&mut self, handle: Handle, t: Duration) {
        match handle {
            Handle::In => self.set_start(t),
            Handle::Out => self.set_end(t),
        }
    }

    pub fn get(&self, handle: Handle) -> Duration {
        match handle {
            Handle::In => self.start,
            Handle::Out => self.end,
        }
    }

    /// Range as a fraction of the clip, for drawing.
    pub fn fractions(&self) -> (f32, f32) {
        (
            fraction(self.start, self.duration),
            fraction(self.end, self.duration),
        )
    }

    /// Where playback goes from `now`: inside the range it stays; at or
    /// after Out, or before In, it goes to In. A range of zero length
    /// stays at In.
    pub fn wrap(&self, now: Duration) -> Duration {
        if now < self.start || now >= self.end {
            self.start
        } else {
            now
        }
    }
}

/// `t / total`, 0 for an empty total.
pub fn fraction(t: Duration, total: Duration) -> f32 {
    if total.is_zero() {
        0.0
    } else {
        (t.as_secs_f64() / total.as_secs_f64()).clamp(0.0, 1.0) as f32
    }
}

/// The handle that a press at `at` (fraction of the timeline) grabs: the
/// nearer one within `tolerance`. When both are at the same place, a press
/// on the right side takes Out and on the left side takes In, so both stay
/// movable.
pub fn pick_handle(trim: &Trim, at: f32, tolerance: f32) -> Option<Handle> {
    let (a, b) = trim.fractions();
    let (da, db) = ((at - a).abs(), (at - b).abs());
    if da > tolerance && db > tolerance {
        return None;
    }
    if (a - b).abs() < f32::EPSILON {
        return Some(if at >= b { Handle::Out } else { Handle::In });
    }
    Some(if da <= db { Handle::In } else { Handle::Out })
}

/// The keyframe at or before `t`. Save copies the streams without a
/// re-encode, so the output starts at that keyframe. Without known
/// keyframes, `t` stays.
pub fn snap_back(keyframes: &[Duration], t: Duration) -> Duration {
    match keyframes.partition_point(|k| *k <= t) {
        0 => keyframes.first().map_or(t, |_| Duration::ZERO).min(t),
        n => keyframes[n - 1],
    }
}

/// One step of the arrow keys. `frame` is a fine step.
pub fn step(now: Duration, back: bool, by: Duration, duration: Duration) -> Duration {
    if back {
        now.saturating_sub(by)
    } else {
        (now + by).min(duration)
    }
}

/// What Save does with one audio track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackMix {
    pub muted: bool,
    /// Linear gain, 0 to `MAX_GAIN`.
    pub gain: f32,
}

impl Default for TrackMix {
    fn default() -> Self {
        Self {
            muted: false,
            gain: 1.0,
        }
    }
}

impl TrackMix {
    /// The gain that Save writes: 0 leaves the track out.
    pub fn output_gain(&self) -> f32 {
        if self.muted || self.gain <= 0.005 {
            0.0
        } else {
            self.gain
        }
    }

    pub fn is_changed(&self) -> bool {
        (self.output_gain() - 1.0).abs() > 0.005
    }
}

/// Estimated output size: the mean bitrate of the file times the output
/// length, without the tracks that Save leaves out.
pub fn estimate_bytes(
    file_bytes: u64,
    duration: Duration,
    length: Duration,
    dropped_audio_bps: u64,
) -> u64 {
    if duration.is_zero() {
        return 0;
    }
    let bps = file_bytes as f64 * 8.0 / duration.as_secs_f64();
    let kept = (bps - dropped_audio_bps as f64).max(0.0);
    (kept * length.as_secs_f64() / 8.0).round() as u64
}

/// Output container of Save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Mkv,
    Mp4,
}

impl Format {
    pub fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("mp4" | "mov") => Self::Mp4,
            _ => Self::Mkv,
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Mp4 => "mp4",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mkv => "MKV",
            Self::Mp4 => "MP4",
        }
    }
}

/// Why Save cannot run now. `None` from `save_block` means it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveBlock {
    Loading,
    Failed,
    Busy,
    EmptyRange,
    NoChange,
}

impl SaveBlock {
    /// The reason, for the tooltip of the disabled button.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Loading => "The clip is still opening.",
            Self::Failed => "The clip cannot be read.",
            Self::Busy => "Wait until the current save, shrink or upload ends.",
            Self::EmptyRange => "In and Out are at the same time. Move Out to the right of In.",
            Self::NoChange => {
                "Nothing to save yet. Set In and Out (I, O), or change a track in Audio."
            }
        }
    }
}

/// The editor facts that the Save rule reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveFacts {
    pub ready: bool,
    pub failed: bool,
    pub busy: bool,
    pub trimmed: bool,
    pub empty_range: bool,
    pub tracks_changed: bool,
    pub format_changed: bool,
}

/// The first reason that blocks Save, or `None`.
pub fn save_block(f: SaveFacts) -> Option<SaveBlock> {
    if f.failed {
        Some(SaveBlock::Failed)
    } else if !f.ready {
        Some(SaveBlock::Loading)
    } else if f.busy {
        Some(SaveBlock::Busy)
    } else if f.empty_range {
        Some(SaveBlock::EmptyRange)
    } else if !(f.trimmed || f.tracks_changed || f.format_changed) {
        Some(SaveBlock::NoChange)
    } else {
        None
    }
}

/// A free output name next to `input`: `<stem>_edit.<ext>`, then
/// `<stem>_edit_2.<ext>` and up. It never returns `input`.
pub fn output_path(input: &Path, format: Format, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = input
        .file_stem()
        .map_or_else(|| "clip".into(), |s| s.to_string_lossy().into_owned());
    for n in 1u32.. {
        let name = if n == 1 {
            format!("{stem}_edit.{}", format.ext())
        } else {
            format!("{stem}_edit_{n}.{}", format.ext())
        };
        let path = dir.join(name);
        if path != input && !exists(&path) {
            return path;
        }
    }
    unreachable!("u32 names run out")
}

/// What Save writes: the range (if not the whole clip) and the audio
/// tracks that change. `tracks` pairs each stream index with its mix.
pub fn export_options(trim: &Trim, tracks: &[(usize, TrackMix)]) -> ExportOptions {
    let ns = |d: Duration| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
    ExportOptions {
        range_ns: (!trim.is_full()).then(|| (ns(trim.start()), ns(trim.end()))),
        audio: tracks
            .iter()
            .filter(|(_, mix)| mix.is_changed())
            .map(|(stream, mix)| TrackEdit {
                stream: *stream,
                gain: mix.output_gain(),
            })
            .collect(),
    }
}

/// The bitrate that Save leaves out: the tracks with an output gain of 0.
/// `tracks` pairs the bitrate of each track (if the file says) with its mix.
pub fn dropped_bps(tracks: &[(Option<u64>, TrackMix)]) -> u64 {
    tracks
        .iter()
        .filter(|(_, mix)| mix.output_gain() == 0.0)
        .map(|(bps, _)| bps.unwrap_or(FALLBACK_AUDIO_BPS))
        .sum()
}

/// Shrink sizes of the popover: the Discord upload limits, in MB. Free
/// accounts have 20 MB, Nitro Basic 50 MB. Nitro has 500 MB or 1 GB
/// (sources differ), so 500 MB fits both.
pub const SHRINK_PRESETS: [(&str, u32); 3] = [("Discord", 20), ("Nitro Basic", 50), ("Nitro", 500)];
/// Range of the custom Shrink size, in MB.
pub const SHRINK_MIN_MB: u32 = 1;
pub const SHRINK_MAX_MB: u32 = 4000;

/// Read the custom Shrink size. The error text says what to type.
pub fn parse_shrink_mb(text: &str) -> Result<u32, String> {
    let range = || format!("Type a size from {SHRINK_MIN_MB} to {SHRINK_MAX_MB} MB.");
    match text.trim().parse::<u32>() {
        Ok(mb) if (SHRINK_MIN_MB..=SHRINK_MAX_MB).contains(&mb) => Ok(mb),
        _ => Err(range()),
    }
}

/// The text for a failed save: what failed and what to do.
pub fn save_error_text(errno: Option<i32>, detail: &str, dir: &Path) -> String {
    let dir = dir.display();
    match errno {
        Some(libc::ENOSPC) | Some(libc::EDQUOT) => {
            format!("The disk is full. Free some space in {dir}, then save again.")
        }
        Some(libc::EROFS) => {
            format!("The folder {dir} is read-only. Move the clip to a writable folder.")
        }
        Some(libc::EACCES) | Some(libc::EPERM) => format!(
            "No permission to write in {dir}. Check the folder permissions, then save again."
        ),
        Some(libc::ENOENT) => {
            "The clip file is gone. It was moved or deleted while it was open.".to_string()
        }
        _ => format!("{detail}. The original clip is unchanged. Try again."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(secs: f64) -> Duration {
        Duration::from_secs_f64(secs)
    }

    #[test]
    fn trim_handles_cannot_cross() {
        let mut t = Trim::new(s(30.0));
        assert!(t.is_full());
        t.set_start(s(10.0));
        t.set_end(s(5.0));
        assert_eq!((t.start(), t.end()), (s(10.0), s(10.0)));
        assert_eq!(t.length(), Duration::ZERO);
        t.set_end(s(99.0));
        assert_eq!(t.end(), s(30.0));
        t.set_start(s(40.0));
        assert_eq!(t.start(), s(30.0));
        assert!(!t.is_full());
    }

    #[test]
    fn marks_never_make_an_empty_range() {
        let mut t = Trim::new(s(30.0));
        t.mark_out(s(10.0));
        t.mark_in(s(20.0));
        assert_eq!((t.start(), t.end()), (s(20.0), s(30.0)));
        t.mark_out(s(5.0));
        assert_eq!((t.start(), t.end()), (Duration::ZERO, s(5.0)));
        t.mark_in(s(2.0));
        assert_eq!((t.start(), t.end()), (s(2.0), s(5.0)));
    }

    #[test]
    fn playback_wraps_inside_the_range() {
        let mut t = Trim::new(s(30.0));
        t.set_start(s(5.0));
        t.set_end(s(10.0));
        assert_eq!(t.wrap(s(7.0)), s(7.0));
        assert_eq!(t.wrap(s(10.0)), s(5.0));
        assert_eq!(t.wrap(s(2.0)), s(5.0));
    }

    #[test]
    fn pick_handle_takes_the_nearer_one() {
        let mut t = Trim::new(s(100.0));
        t.set_start(s(20.0));
        t.set_end(s(80.0));
        assert_eq!(pick_handle(&t, 0.21, 0.02), Some(Handle::In));
        assert_eq!(pick_handle(&t, 0.79, 0.02), Some(Handle::Out));
        assert_eq!(pick_handle(&t, 0.5, 0.02), None);
        // Both at one place: the side of the press decides.
        t.set_end(s(20.0));
        assert_eq!(pick_handle(&t, 0.205, 0.02), Some(Handle::Out));
        assert_eq!(pick_handle(&t, 0.195, 0.02), Some(Handle::In));
    }

    #[test]
    fn snap_back_finds_the_keyframe_before() {
        let keys = [s(0.0), s(2.0), s(4.0)];
        assert_eq!(snap_back(&keys, s(3.9)), s(2.0));
        assert_eq!(snap_back(&keys, s(4.0)), s(4.0));
        assert_eq!(snap_back(&keys, s(9.0)), s(4.0));
        assert_eq!(snap_back(&[], s(3.3)), s(3.3));
        assert_eq!(snap_back(&[s(1.0)], s(0.5)), Duration::ZERO);
    }

    #[test]
    fn steps_stop_at_the_ends() {
        assert_eq!(step(s(0.5), true, s(1.0), s(10.0)), Duration::ZERO);
        assert_eq!(step(s(9.5), false, s(1.0), s(10.0)), s(10.0));
        assert_eq!(step(s(5.0), false, s(1.0), s(10.0)), s(6.0));
    }

    #[test]
    fn size_estimate_scales_with_length_and_drops_tracks() {
        // 30 MB over 30 s is 8 Mbit/s.
        let full = estimate_bytes(30_000_000, s(30.0), s(30.0), 0);
        assert_eq!(full, 30_000_000);
        assert_eq!(estimate_bytes(30_000_000, s(30.0), s(10.0), 0), 10_000_000);
        // A dropped 128 kbit/s track saves 16 kB each second.
        assert_eq!(
            estimate_bytes(30_000_000, s(30.0), s(10.0), 128_000),
            9_840_000
        );
        assert_eq!(estimate_bytes(1, Duration::ZERO, s(1.0), 0), 0);
        assert_eq!(estimate_bytes(1000, s(1.0), s(1.0), 1_000_000), 0);
    }

    #[test]
    fn mix_gain_and_change() {
        assert!(!TrackMix::default().is_changed());
        let muted = TrackMix {
            muted: true,
            gain: 1.0,
        };
        assert_eq!(muted.output_gain(), 0.0);
        assert!(muted.is_changed());
        let zero = TrackMix {
            muted: false,
            gain: 0.0,
        };
        assert_eq!(zero.output_gain(), 0.0);
        let loud = TrackMix {
            muted: false,
            gain: 1.5,
        };
        assert!(loud.is_changed());
    }

    fn facts() -> SaveFacts {
        SaveFacts {
            ready: true,
            failed: false,
            busy: false,
            trimmed: true,
            empty_range: false,
            tracks_changed: false,
            format_changed: false,
        }
    }

    #[test]
    fn save_rules() {
        assert_eq!(save_block(facts()), None);
        let f = SaveFacts {
            trimmed: false,
            ..facts()
        };
        assert_eq!(save_block(f), Some(SaveBlock::NoChange));
        assert_eq!(
            save_block(SaveFacts {
                tracks_changed: true,
                ..f
            }),
            None
        );
        assert_eq!(
            save_block(SaveFacts {
                format_changed: true,
                ..f
            }),
            None
        );
        assert_eq!(
            save_block(SaveFacts {
                empty_range: true,
                ..facts()
            }),
            Some(SaveBlock::EmptyRange)
        );
        assert_eq!(
            save_block(SaveFacts {
                busy: true,
                ..facts()
            }),
            Some(SaveBlock::Busy)
        );
        assert_eq!(
            save_block(SaveFacts {
                ready: false,
                ..facts()
            }),
            Some(SaveBlock::Loading)
        );
        assert_eq!(
            save_block(SaveFacts {
                failed: true,
                ready: false,
                ..facts()
            }),
            Some(SaveBlock::Failed)
        );
        for b in [
            SaveBlock::Loading,
            SaveBlock::Failed,
            SaveBlock::Busy,
            SaveBlock::EmptyRange,
            SaveBlock::NoChange,
        ] {
            assert!(b.reason().ends_with('.'));
        }
    }

    #[test]
    fn output_names_never_overwrite() {
        let input = Path::new("/c/Revry_2026-12-09_14-03-22.mkv");
        let taken = |p: &Path| p.ends_with("Revry_2026-12-09_14-03-22_edit.mkv");
        assert_eq!(
            output_path(input, Format::Mkv, |_| false),
            Path::new("/c/Revry_2026-12-09_14-03-22_edit.mkv")
        );
        assert_eq!(
            output_path(input, Format::Mkv, taken),
            Path::new("/c/Revry_2026-12-09_14-03-22_edit_2.mkv")
        );
        assert_eq!(
            output_path(input, Format::Mp4, |_| false),
            Path::new("/c/Revry_2026-12-09_14-03-22_edit.mp4")
        );
        assert_eq!(Format::from_path(Path::new("a.MP4")), Format::Mp4);
        assert_eq!(Format::from_path(Path::new("a.webm")), Format::Mkv);
    }

    #[test]
    fn save_errors_say_what_to_do() {
        let dir = Path::new("/clips");
        assert!(save_error_text(Some(libc::ENOSPC), "x", dir).contains("disk is full"));
        assert!(save_error_text(Some(libc::EROFS), "x", dir).contains("read-only"));
        assert!(save_error_text(Some(libc::EACCES), "x", dir).contains("permission"));
        assert!(save_error_text(None, "ffmpeg: bad data", dir).contains("unchanged"));
    }

    #[test]
    fn export_options_keep_only_changes() {
        let mut t = Trim::new(s(30.0));
        let loud = TrackMix {
            muted: false,
            gain: 1.5,
        };
        let muted = TrackMix {
            muted: true,
            gain: 1.0,
        };
        let full = export_options(&t, &[(1, TrackMix::default())]);
        assert_eq!(full.range_ns, None);
        assert!(full.audio.is_empty());
        t.set_start(s(2.0));
        t.set_end(s(4.5));
        let o = export_options(&t, &[(1, loud), (2, TrackMix::default()), (3, muted)]);
        assert_eq!(o.range_ns, Some((2_000_000_000, 4_500_000_000)));
        assert_eq!(
            o.audio,
            vec![
                TrackEdit {
                    stream: 1,
                    gain: 1.5
                },
                TrackEdit {
                    stream: 3,
                    gain: 0.0
                }
            ]
        );
        assert_eq!(
            dropped_bps(&[(Some(96_000), muted), (None, muted), (Some(1), loud)]),
            96_000 + FALLBACK_AUDIO_BPS
        );
    }

    #[test]
    fn custom_shrink_size() {
        assert_eq!(parse_shrink_mb(" 8 "), Ok(8));
        assert!(parse_shrink_mb("0").is_err());
        assert!(parse_shrink_mb("abc").unwrap_err().contains("1 to 4000 MB"));
        assert!(parse_shrink_mb("4001").is_err());
    }
}
