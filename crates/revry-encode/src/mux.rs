//! Save a snapshot to a file, and trim or mute tracks by stream copy.

use std::path::Path;

use ff::{Dictionary, Rational, Rescale, encoder, format, media};
use ffmpeg_next as ff;

use crate::buffer::Snapshot;
use crate::{EncodeError, StreamParams, init};

/// Output container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Container {
    #[default]
    Mkv,
    /// Fragmented MP4.
    Mp4,
}

impl Container {
    /// Pick from the file extension: `.mp4` and `.m4v` give MP4, else MKV.
    pub fn from_path(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()) {
            Some(e) if e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("m4v") => Self::Mp4,
            _ => Self::Mkv,
        }
    }

    pub(crate) fn muxer(self) -> &'static str {
        match self {
            Self::Mkv => "matroska",
            Self::Mp4 => "mp4",
        }
    }

    pub(crate) fn header_options(self) -> Dictionary<'static> {
        let mut d = Dictionary::new();
        if self == Self::Mp4 {
            d.set("movflags", "frag_keyframe+empty_moov+default_base_moof");
        }
        d
    }
}

pub(crate) fn open_output(
    path: &Path,
    container: Container,
) -> Result<format::context::Output, EncodeError> {
    Ok(format::output_as(path, container.muxer())?)
}

/// Add a stream that copies `parameters` and `metadata` (title, language).
pub(crate) fn add_copy_stream(
    octx: &mut format::context::Output,
    parameters: ff::codec::Parameters,
    metadata: Dictionary<'_>,
) -> Result<(), EncodeError> {
    let mut ost = octx.add_stream(encoder::find(ff::codec::Id::None))?;
    ost.set_parameters(parameters);
    ost.set_metadata(metadata);
    // The source tag can be wrong for the output container. Let the muxer pick.
    // A constant frame rate of the encoder goes to the stream, so the muxer
    // writes it (Matroska `DefaultDuration`). Without it the muxer guesses
    // the rate from packet durations that its time base rounds.
    // SAFETY: `codecpar` and the stream are valid while the stream exists.
    unsafe {
        let par = ost.parameters().as_mut_ptr();
        (*par).codec_tag = 0;
        let rate = (*par).framerate;
        if rate.num > 0 && rate.den > 0 {
            (*ost.as_mut_ptr()).avg_frame_rate = rate;
            (*ost.as_mut_ptr()).r_frame_rate = rate;
        }
    }
    Ok(())
}

/// The default MP4 handler names. They are not track titles.
const DEFAULT_HANDLERS: [&str; 2] = ["SoundHandler", "VideoHandler"];

/// The title of a stream. MKV keeps it in `title`. MP4 keeps it only as
/// the handler name, so a handler name other than the default counts too.
pub fn stream_title(meta: &ff::DictionaryRef<'_>) -> Option<String> {
    let title = meta.get("title").or_else(|| meta.get("TITLE"));
    let handler = meta
        .get("handler_name")
        .filter(|h| !DEFAULT_HANDLERS.contains(&h.trim()));
    title
        .or(handler)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// Set the title of a stream for both containers: `title` for MKV and
/// `handler_name` for MP4, which drops `title` on a track.
fn set_title(d: &mut Dictionary<'_>, title: &str) {
    d.set("title", title);
    d.set("handler_name", title);
}

/// Container metadata of one stream: its title, and the language `und`
/// for audio.
pub(crate) fn stream_metadata(s: &StreamParams) -> Dictionary<'static> {
    let mut d = Dictionary::new();
    if let Some(t) = &s.title {
        set_title(&mut d, t);
    }
    if s.parameters.medium() == media::Type::Audio {
        d.set("language", "und");
    }
    d
}

/// The title and language of an input stream. Other tags (for example
/// the Matroska `DURATION`) can be wrong after a remux, so they stay out.
pub(crate) fn copied_metadata(ist: &format::stream::Stream<'_>) -> Dictionary<'static> {
    let meta = ist.metadata();
    let mut d = Dictionary::new();
    if let Some(t) = stream_title(&meta) {
        set_title(&mut d, &t);
    }
    if let Some(lang) = meta.get("language").or_else(|| meta.get("LANGUAGE")) {
        d.set("language", lang);
    }
    d
}

/// Save a snapshot by stream copy. Timestamps start at 0.
///
/// `streams[i]` describes packets with `stream_index == i`. The first
/// packet (a video keyframe) sets the start. Packets of other streams
/// that start before it are dropped, so all tracks start together.
pub fn save(
    snapshot: &Snapshot,
    streams: &[StreamParams],
    path: &Path,
    container: Container,
) -> Result<(), EncodeError> {
    init()?;
    let first = snapshot.packets.first().ok_or(EncodeError::Empty)?;
    if let Some(p) = snapshot
        .packets
        .iter()
        .find(|p| p.stream_index >= streams.len())
    {
        return Err(EncodeError::UnknownStream(p.stream_index));
    }
    let mut octx = open_output(path, container)?;
    for s in streams {
        add_copy_stream(&mut octx, s.parameters.clone(), stream_metadata(s))?;
    }
    octx.write_header_with(container.header_options())?;
    // The muxer sets the stream time bases in the header step.
    let out_tb: Vec<Rational> = octx.streams().map(|s| s.time_base()).collect();
    let in_tb: Vec<Rational> = streams.iter().map(|s| s.time_base).collect();
    let offsets = stream_offsets(first.pts, in_tb[first.stream_index], &in_tb);
    let first_index = first.stream_index;
    let first_pts = first
        .pts
        .rescale(in_tb[first_index], Rational(1, 1_000_000_000));
    for p in &snapshot.packets {
        let tb = in_tb[p.stream_index];
        if p.stream_index != first_index
            && p.pts.rescale(tb, Rational(1, 1_000_000_000)) < first_pts
        {
            continue;
        }
        let offset = offsets[p.stream_index];
        let mut pkt = ff::Packet::copy(&p.data);
        pkt.set_pts(Some(p.pts - offset));
        pkt.set_dts(Some(p.dts - offset));
        pkt.set_duration(p.duration);
        if p.keyframe {
            pkt.set_flags(ff::packet::Flags::KEY);
        }
        pkt.set_stream(p.stream_index);
        pkt.rescale_ts(streams[p.stream_index].time_base, out_tb[p.stream_index]);
        pkt.write_interleaved(&mut octx)?;
    }
    octx.write_trailer()?;
    Ok(())
}

/// The start offset in the time base of each stream.
///
/// `start` is in `start_tb` (the time base of the first packet). Each
/// stream gets the same instant in its own time base (`av_rescale_q`), so
/// a stream with a different time base (audio at 1/48000) stays in sync.
fn stream_offsets(start: i64, start_tb: Rational, tbs: &[Rational]) -> Vec<i64> {
    tbs.iter().map(|&tb| start.rescale(start_tb, tb)).collect()
}

/// Save a snapshot as MKV.
pub fn save_mkv(
    snapshot: &Snapshot,
    streams: &[StreamParams],
    path: &Path,
) -> Result<(), EncodeError> {
    save(snapshot, streams, path, Container::Mkv)
}

/// What `remux` changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemuxOptions {
    /// Keep `[in, out)` in nanoseconds. The video start moves back to the
    /// keyframe at or before `in`. Timestamps then start at that keyframe.
    /// Other streams keep the packets with pts in `[start, out)`. Without
    /// a range, all packets of the kept streams are copied unchanged.
    pub range_ns: Option<(i64, i64)>,
    /// Input stream indices to leave out.
    pub drop_streams: Vec<usize>,
}

pub(crate) fn to_ns(ts: i64, tb: Rational) -> i64 {
    ts.rescale(tb, Rational(1, 1_000_000_000))
}

/// Fills a missing dts and duration, as the `ffmpeg` command line tool does.
///
/// Matroska stores only pts. Its demuxer gives no dts for the first
/// `video_delay` packets, and the muxer rejects packets without timestamps.
/// The first dts is `pts - video_delay * frame duration`. Each later dts
/// is the previous dts plus the packet duration.
pub(crate) struct DtsFill {
    delay: i64,
    /// Frame duration in stream time-base units, from the average frame rate.
    frame: i64,
    prev: Option<i64>,
    next: Option<i64>,
}

impl DtsFill {
    pub(crate) fn new(st: &format::stream::Stream<'_>) -> Self {
        // SAFETY: `codecpar` is valid while the input context exists.
        let delay = unsafe { (*st.parameters().as_ptr()).video_delay };
        let fps = st.avg_frame_rate();
        let frame = if fps.numerator() > 0 && fps.denominator() > 0 {
            1.rescale(fps.invert(), st.time_base())
        } else {
            0
        };
        Self {
            delay: i64::from(delay),
            frame,
            prev: None,
            next: None,
        }
    }

    pub(crate) fn apply(&mut self, pkt: &mut ff::Packet) {
        let dur = if pkt.duration() > 0 {
            pkt.duration()
        } else {
            // The Matroska demuxer often gives no duration. MP4 needs it for
            // the last packet of each fragment.
            pkt.set_duration(self.frame);
            self.frame
        };
        let dts = match pkt.dts() {
            Some(d) => d,
            None => {
                let mut d = if dur > 0 {
                    self.next
                        .unwrap_or_else(|| pkt.pts().unwrap_or(0) - self.delay * dur)
                } else if let Some(p) = pkt.pts() {
                    p
                } else {
                    self.prev.map_or(0, |p| p + 1)
                };
                if let Some(prev) = self.prev {
                    d = d.max(prev + 1);
                }
                if let Some(p) = pkt.pts() {
                    d = d.min(p);
                }
                pkt.set_dts(Some(d));
                d
            }
        };
        self.prev = Some(dts);
        self.next = Some(dts + dur);
    }
}

/// Rebases one packet to the output start and writes it.
pub(crate) fn write_remuxed(
    octx: &mut format::context::Output,
    mut pkt: ff::Packet,
    dts_fill: &mut DtsFill,
    start_ns: i64,
    tb: Rational,
    out_index: Option<usize>,
    out_tb: &[Rational],
) -> Result<(), EncodeError> {
    let Some(o) = out_index else { return Ok(()) };
    dts_fill.apply(&mut pkt);
    let off = start_ns.rescale(Rational(1, 1_000_000_000), tb);
    if let Some(p) = pkt.pts() {
        pkt.set_pts(Some(p - off));
    }
    if let Some(d) = pkt.dts() {
        pkt.set_dts(Some(d - off));
    }
    pkt.rescale_ts(tb, out_tb[o]);
    pkt.set_stream(o);
    pkt.set_position(-1);
    pkt.write_interleaved(octx)?;
    Ok(())
}

/// What `remux` does with one input packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    Write,
    /// Keep the packet until the start is known, then ask again.
    Hold,
    Skip,
    /// All kept streams passed the range end.
    Stop,
}

/// Packet selection of `remux`. It has no I/O, so unit tests cover it.
///
/// - Without a range, all packets of kept streams are written.
/// - With a range `[in, out)`, the reference stream starts at its first
///   keyframe (the seek puts it at or before `in`). Its pts sets the start.
///   It skips later packets with a pts before the start (open GOP).
///   The reference stream ends at the first packet with dts at or after
///   `out`.
/// - Each other stream is selected by its own timestamps: a packet is
///   written if `start <= pts < out`. Packets read before the start is known
///   are held and asked again.
/// - A stream is done at its first packet with a timestamp at or after
///   `out`. When all kept streams are done, the selection stops.
pub(crate) struct Selector {
    end_ns: Option<i64>,
    reference: usize,
    start_ns: Option<i64>,
    /// For each input stream: dropped, or past the range end.
    done: Vec<bool>,
}

impl Selector {
    pub(crate) fn new(range_ns: Option<(i64, i64)>, reference: usize, kept: &[bool]) -> Self {
        Self {
            end_ns: range_ns.map(|(_, b)| b),
            reference,
            start_ns: if range_ns.is_some() { None } else { Some(0) },
            done: kept.iter().map(|k| !k).collect(),
        }
    }

    /// The start of the output in ns, once known.
    pub(crate) fn start_ns(&self) -> Option<i64> {
        self.start_ns
    }

    pub(crate) fn pick(
        &mut self,
        i: usize,
        key: bool,
        pts_ns: Option<i64>,
        dts_ns: Option<i64>,
    ) -> Pick {
        if self.done.get(i).copied().unwrap_or(true) {
            return Pick::Skip;
        }
        let Some(end) = self.end_ns else {
            return Pick::Write;
        };
        let pick = if i == self.reference {
            if self.start_ns.is_none() {
                if !key {
                    return Pick::Skip;
                }
                self.start_ns = Some(pts_ns.or(dts_ns).unwrap_or(0));
            }
            // An open GOP has leading pictures that show before the
            // keyframe and need frames before it. They would get a
            // negative pts, and a decoder cannot show them.
            if pts_ns.is_some_and(|t| self.start_ns.is_some_and(|s| t < s)) {
                return Pick::Skip;
            }
            // Decode order: a packet with dts before the end can still be
            // a reference for a frame shown before the end.
            if dts_ns.or(pts_ns).is_some_and(|t| t >= end) {
                self.done[i] = true;
                Pick::Skip
            } else {
                Pick::Write
            }
        } else {
            let Some(start) = self.start_ns else {
                return Pick::Hold;
            };
            match pts_ns.or(dts_ns) {
                Some(t) if t >= end => {
                    if dts_ns.unwrap_or(t) >= end {
                        self.done[i] = true;
                    }
                    Pick::Skip
                }
                Some(t) if t < start => Pick::Skip,
                _ => Pick::Write,
            }
        };
        if self.done.iter().all(|d| *d) {
            Pick::Stop
        } else {
            pick
        }
    }
}

/// Copy `input` to `output` with stream copy. No re-encode.
///
/// The output container comes from the output extension (`Container::from_path`).
pub fn remux(input: &Path, output: &Path, opts: &RemuxOptions) -> Result<(), EncodeError> {
    init()?;
    let mut ictx = format::input(input)?;
    let container = Container::from_path(output);
    let mut octx = open_output(output, container)?;

    // Input index -> output index.
    let mut map: Vec<Option<usize>> = Vec::new();
    let mut in_tb: Vec<Rational> = Vec::new();
    let mut dts_fill: Vec<DtsFill> = Vec::new();
    for ist in ictx.streams() {
        in_tb.push(ist.time_base());
        dts_fill.push(DtsFill::new(&ist));
        if opts.drop_streams.contains(&ist.index()) {
            map.push(None);
        } else {
            map.push(Some(octx.nb_streams() as usize));
            add_copy_stream(&mut octx, ist.parameters(), copied_metadata(&ist))?;
        }
    }
    let reference = ictx
        .streams()
        .best(media::Type::Video)
        .map(|s| s.index())
        .filter(|i| map[*i].is_some())
        .or_else(|| map.iter().position(Option::is_some))
        .ok_or(EncodeError::Empty)?;

    octx.write_header_with(container.header_options())?;
    let out_tb: Vec<Rational> = octx.streams().map(|s| s.time_base()).collect();

    if let Some((a, _)) = opts.range_ns {
        // `seek` uses AV_TIME_BASE (microseconds). FFmpeg-next passes the
        // range end as the inclusive max, so the demuxer picks the
        // keyframe at or before the in point.
        let ts = a / 1000;
        ictx.seek(ts, ..ts)?;
    }
    let kept: Vec<bool> = map.iter().map(Option::is_some).collect();
    let mut select = Selector::new(opts.range_ns, reference, &kept);
    // Packets read before the start is known, with their input index.
    let mut held: Vec<(usize, ff::Packet)> = Vec::new();

    for (ist, pkt) in ictx.packets() {
        let i = ist.index();
        let tb = in_tb[i];
        let pts_ns = pkt.pts().map(|t| to_ns(t, tb));
        let dts_ns = pkt.dts().map(|t| to_ns(t, tb));
        match select.pick(i, pkt.is_key(), pts_ns, dts_ns) {
            Pick::Skip => continue,
            Pick::Stop => break,
            Pick::Hold => {
                held.push((i, pkt));
                continue;
            }
            Pick::Write => {}
        }
        let start = select.start_ns().unwrap_or(0);
        // The first written packet sets the start. Write the held packets
        // that are in range first.
        for (hi, hpkt) in std::mem::take(&mut held) {
            let htb = in_tb[hi];
            let hpts = hpkt.pts().map(|t| to_ns(t, htb));
            let hdts = hpkt.dts().map(|t| to_ns(t, htb));
            if select.pick(hi, hpkt.is_key(), hpts, hdts) == Pick::Write {
                write_remuxed(
                    &mut octx,
                    hpkt,
                    &mut dts_fill[hi],
                    start,
                    htb,
                    map[hi],
                    &out_tb,
                )?;
            }
        }
        write_remuxed(&mut octx, pkt, &mut dts_fill[i], start, tb, map[i], &out_tb)?;
    }
    octx.write_trailer()?;
    Ok(())
}

/// Keep `[in_ns, out_ns)` of `input`. The start snaps back to a keyframe.
pub fn trim(input: &Path, output: &Path, in_ns: i64, out_ns: i64) -> Result<(), EncodeError> {
    if out_ns <= in_ns {
        return Err(EncodeError::BadRange(in_ns, out_ns));
    }
    remux(
        input,
        output,
        &RemuxOptions {
            range_ns: Some((in_ns, out_ns)),
            drop_streams: Vec::new(),
        },
    )
}

/// Copy `input` without the given stream indices.
pub fn mute_tracks(input: &Path, output: &Path, tracks: &[usize]) -> Result<(), EncodeError> {
    remux(
        input,
        output,
        &RemuxOptions {
            range_ns: None,
            drop_streams: tracks.to_vec(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;

    #[test]
    fn offsets_rescale_into_each_time_base() {
        let us = Rational(1, 1_000_000);
        let audio = Rational(1, 48_000);
        // 2.5 s in microseconds.
        let off = stream_offsets(2_500_000, us, &[us, audio]);
        assert_eq!(off, vec![2_500_000, 120_000]);
        // Start from an audio packet: 48000 ticks is 1 s.
        let off = stream_offsets(48_000, audio, &[us, audio]);
        assert_eq!(off, vec![1_000_000, 48_000]);
    }

    #[test]
    fn mute_copies_audio_before_first_keyframe() {
        let mut s = Selector::new(None, 0, &[true, true, false]);
        assert_eq!(s.pick(1, true, Some(0), Some(0)), Pick::Write);
        assert_eq!(s.pick(0, false, Some(0), Some(0)), Pick::Write);
        assert_eq!(s.pick(2, true, Some(0), Some(0)), Pick::Skip);
        assert_eq!(s.pick(1, true, Some(10_000 * MS), None), Pick::Write);
        assert_eq!(s.start_ns(), Some(0));
    }

    #[test]
    fn trim_holds_audio_until_video_keyframe() {
        let mut s = Selector::new(Some((1000 * MS, 3000 * MS)), 0, &[true, true]);
        // Audio before the keyframe in demux order.
        assert_eq!(s.pick(1, true, Some(900 * MS), None), Pick::Hold);
        assert_eq!(s.pick(1, true, Some(950 * MS), None), Pick::Hold);
        // Video before its keyframe is skipped.
        assert_eq!(s.pick(0, false, Some(850 * MS), None), Pick::Skip);
        assert_eq!(s.pick(0, true, Some(920 * MS), None), Pick::Write);
        assert_eq!(s.start_ns(), Some(920 * MS));
        // Held packets asked again: before the start, skip; after, write.
        assert_eq!(s.pick(1, true, Some(900 * MS), None), Pick::Skip);
        assert_eq!(s.pick(1, true, Some(950 * MS), None), Pick::Write);
    }

    #[test]
    fn trim_keeps_audio_after_video_end() {
        let mut s = Selector::new(Some((0, 2000 * MS)), 0, &[true, true]);
        assert_eq!(s.pick(0, true, Some(0), Some(0)), Pick::Write);
        // Video passes the end first.
        assert_eq!(
            s.pick(0, false, Some(2000 * MS), Some(2000 * MS)),
            Pick::Skip
        );
        assert_eq!(
            s.pick(0, false, Some(2100 * MS), Some(2100 * MS)),
            Pick::Skip
        );
        // In-range audio after the video end is still written.
        assert_eq!(s.pick(1, true, Some(1990 * MS), None), Pick::Write);
        // Audio at the end: all streams done.
        assert_eq!(s.pick(1, true, Some(2000 * MS), None), Pick::Stop);
    }

    #[test]
    fn trim_video_reference_frame_before_end_is_written() {
        let mut s = Selector::new(Some((0, 1000 * MS)), 0, &[true]);
        assert_eq!(s.pick(0, true, Some(0), Some(0)), Pick::Write);
        // pts after the end, dts before: other frames may refer to it.
        assert_eq!(
            s.pick(0, false, Some(1050 * MS), Some(990 * MS)),
            Pick::Write
        );
        assert_eq!(
            s.pick(0, false, Some(1000 * MS), Some(1000 * MS)),
            Pick::Stop
        );
    }

    #[test]
    fn trim_skips_leading_pictures_of_an_open_gop() {
        let mut s = Selector::new(Some((1000 * MS, 3000 * MS)), 0, &[true]);
        assert_eq!(
            s.pick(0, true, Some(1000 * MS), Some(1000 * MS)),
            Pick::Write
        );
        // Shown before the keyframe, decoded after it.
        assert_eq!(
            s.pick(0, false, Some(960 * MS), Some(1040 * MS)),
            Pick::Skip
        );
        assert_eq!(
            s.pick(0, false, Some(1080 * MS), Some(1080 * MS)),
            Pick::Write
        );
    }

    #[test]
    fn dts_fill_zero_duration_stays_monotonic() {
        let mut fill = DtsFill {
            delay: 0,
            frame: 0,
            prev: None,
            next: None,
        };
        let mut p0 = ff::Packet::empty();
        p0.set_pts(Some(0));
        fill.apply(&mut p0);
        assert_eq!(p0.dts(), Some(0));

        let mut p1 = ff::Packet::empty();
        p1.set_pts(Some(20));
        fill.apply(&mut p1);
        assert_eq!(p1.dts(), Some(20));

        let mut p2 = ff::Packet::empty();
        fill.apply(&mut p2);
        assert_eq!(p2.dts(), Some(21));
    }

    #[test]
    fn dts_fill_does_not_ratchet_or_exceed_pts() {
        let mut fill = DtsFill {
            delay: 0,
            frame: 17,
            prev: None,
            next: None,
        };
        for ts in [0, 16, 33, 50] {
            let mut p = ff::Packet::empty();
            p.set_pts(Some(ts));
            p.set_dts(Some(ts));
            fill.apply(&mut p);
            assert_eq!(p.dts(), Some(ts));
        }
        // Synthesized DTS clamps to pts (66) instead of emitting 67 > 66.
        let mut p = ff::Packet::empty();
        p.set_pts(Some(66));
        fill.apply(&mut p);
        assert_eq!(p.dts(), Some(66));
    }
}
