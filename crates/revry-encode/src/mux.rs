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

    fn muxer(self) -> &'static str {
        match self {
            Self::Mkv => "matroska",
            Self::Mp4 => "mp4",
        }
    }

    fn header_options(self) -> Dictionary<'static> {
        let mut d = Dictionary::new();
        if self == Self::Mp4 {
            d.set("movflags", "frag_keyframe+empty_moov+default_base_moof");
        }
        d
    }
}

fn open_output(path: &Path, container: Container) -> Result<format::context::Output, EncodeError> {
    Ok(format::output_as(path, container.muxer())?)
}

/// Add a stream that copies `parameters`.
fn add_copy_stream(
    octx: &mut format::context::Output,
    parameters: ff::codec::Parameters,
) -> Result<(), EncodeError> {
    let mut ost = octx.add_stream(encoder::find(ff::codec::Id::None))?;
    ost.set_parameters(parameters);
    // The source tag can be wrong for the output container. Let the muxer pick.
    // SAFETY: `codecpar` is valid while the stream exists.
    unsafe {
        (*ost.parameters().as_mut_ptr()).codec_tag = 0;
    }
    Ok(())
}

/// Save a snapshot by stream copy. Timestamps start at 0.
///
/// `streams[i]` describes packets with `stream_index == i`.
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
        add_copy_stream(&mut octx, s.parameters.clone())?;
    }
    octx.write_header_with(container.header_options())?;
    // The muxer sets the stream time bases in the header step.
    let out_tb: Vec<Rational> = octx.streams().map(|s| s.time_base()).collect();
    let offset = first.pts;
    for p in &snapshot.packets {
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
    /// Keep `[in, out)` in nanoseconds. The start moves back to the
    /// keyframe at or before `in`. Timestamps then start at 0.
    pub range_ns: Option<(i64, i64)>,
    /// Input stream indices to leave out.
    pub drop_streams: Vec<usize>,
}

fn to_ns(ts: i64, tb: Rational) -> i64 {
    ts.rescale(tb, Rational(1, 1_000_000_000))
}

/// Fills a missing dts and duration, as the `ffmpeg` command line tool does.
///
/// Matroska stores only pts. Its demuxer gives no dts for the first
/// `video_delay` packets, and the muxer rejects packets without timestamps.
/// The first dts is `pts - video_delay * frame duration`. Each later dts
/// is the previous dts plus the packet duration.
struct DtsFill {
    delay: i64,
    /// Frame duration in stream time-base units, from the average frame rate.
    frame: i64,
    next: Option<i64>,
}

impl DtsFill {
    fn new(st: &format::stream::Stream<'_>) -> Self {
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
            next: None,
        }
    }

    fn apply(&mut self, pkt: &mut ff::Packet) {
        let dur = if pkt.duration() > 0 {
            pkt.duration()
        } else {
            // The Matroska demuxer often gives no duration. MP4 needs it for
            // the last packet of each fragment.
            pkt.set_duration(self.frame);
            self.frame
        };
        let next = *self
            .next
            .get_or_insert_with(|| pkt.pts().unwrap_or(0) - self.delay * dur);
        let dts = match pkt.dts() {
            Some(d) => d,
            None => {
                pkt.set_dts(Some(next));
                next
            }
        };
        self.next = Some(dts.max(next) + dur);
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
            add_copy_stream(&mut octx, ist.parameters())?;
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

    let (start_req, end_ns) = match opts.range_ns {
        Some((a, b)) => {
            // `seek` uses AV_TIME_BASE (microseconds). FFmpeg-next passes the
            // range end as the inclusive max, so the demuxer picks the
            // keyframe at or before the in point.
            let ts = a / 1000;
            ictx.seek(ts, ..ts)?;
            (Some(a), b)
        }
        None => (None, i64::MAX),
    };
    // Start time in ns. Set at the first reference keyframe.
    let mut start_ns: Option<i64> = None;

    for (ist, mut pkt) in ictx.packets() {
        let i = ist.index();
        let Some(o) = map[i] else { continue };
        let tb = in_tb[i];
        let pts_ns = pkt.pts().map(|t| to_ns(t, tb));
        let start = match start_ns {
            Some(s) => s,
            None if i == reference && pkt.is_key() => {
                let s = if start_req.is_some() {
                    pts_ns.unwrap_or(0)
                } else {
                    0
                };
                start_ns = Some(s);
                s
            }
            None => continue,
        };
        if i != reference && pts_ns.is_some_and(|p| p < start || p >= end_ns) {
            continue;
        }
        dts_fill[i].apply(&mut pkt);
        let dts_ns = pkt.dts().map_or(0, |t| to_ns(t, tb));
        if i == reference && dts_ns >= end_ns {
            break;
        }
        let off = start.rescale(Rational(1, 1_000_000_000), tb);
        if let Some(p) = pkt.pts() {
            pkt.set_pts(Some(p - off));
        }
        if let Some(d) = pkt.dts() {
            pkt.set_dts(Some(d - off));
        }
        pkt.rescale_ts(tb, out_tb[o]);
        pkt.set_stream(o);
        pkt.set_position(-1);
        pkt.write_interleaved(&mut octx)?;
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
