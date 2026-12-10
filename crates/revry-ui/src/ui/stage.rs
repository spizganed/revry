//! The stage: the player picture, the transport, the action strip (Save,
//! Shrink, size estimate) and the editor deck under the picture.
//!
//! The decoder thread runs ahead into a small queue. On each display frame
//! while the clip plays, `advance` takes the newest frame whose time has
//! come and shows it. A frame that is replaced before it was drawn counts
//! as dropped. With a trim range, playback loops inside the range.

mod deck;
mod jobs;
mod upload;

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use gpui_kit::TestSupportExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::InputState;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Animation, AnimationExt, AnyElement, App, AppContext, Bounds, Context, ElementId, Entity,
    EventEmitter, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    ObjectFit, ParentElement, Pixels, Render, RenderImage, SharedString, Styled, StyledImage,
    Subscription, Task, Window, canvas, div, img, relative,
};

pub use deck::DeckTab;
use jobs::{Job, Snack};
pub use upload::UploadRemotes;

use super::widgets::{key_hint, keycap, message};
use crate::cloud::CloudPaths;
use crate::edit::{self, Format, Handle, MAX_GAIN, SaveBlock, SaveFacts, TrackMix, Trim};
use crate::library::{Clip, format_timecode};
use crate::media::{self, ClipFacts, Decoder, DecoderEvent, VideoFrame, VideoInfo};
use crate::tokens::{Look, Motion, PROGRESS_DELAY, size, space, text};

/// A new picture size goes to the decoder only when it differs by more
/// than this many pixels, so a window drag does not rebuild the scaler on
/// each frame.
const RESIZE_SLACK: u32 = 16;

/// Player counters, for the spike and the bench mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayStats {
    /// Frames drawn.
    pub presented: u64,
    /// Frames decoded but replaced before they were drawn.
    pub dropped: u64,
}

/// What the stage shows when no clip is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmptyHint {
    /// The library is empty: how to save the first clip.
    NoClips { hotkey: String },
    /// Clips exist, none is open.
    PickClip,
}

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Empty,
    Opening { since: Instant },
    Ready,
    Failed(String),
}

/// The open clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageClip {
    pub path: PathBuf,
    pub title: SharedString,
    pub detail: SharedString,
    /// File size, for the Shrink presets that the clip already fits.
    pub bytes: u64,
}

/// A new clip file from Save or Shrink. The app scans the folder again and
/// selects the new clip if the stage still shows `source`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageEvent {
    Created {
        path: PathBuf,
        source: PathBuf,
    },
    /// "Connect a provider" in the Upload popover: open Settings, Cloud.
    OpenCloud,
}

struct Bench {
    length: Duration,
    started: Option<(Instant, f64)>,
}

/// A fact that a background thread finds.
#[derive(Debug, Clone, PartialEq)]
enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

/// What the loader task of a clip finds.
enum Loaded {
    Facts(Result<ClipFacts, String>),
    Keyframes(Vec<Duration>),
    Strip(usize, Result<PathBuf, String>),
}

/// The edit of the open clip. A new clip gets a new editor.
struct Editor {
    /// File size, for the estimate.
    bytes: u64,
    facts: Load<ClipFacts>,
    keyframes: Vec<Duration>,
    strip: Vec<Option<Result<PathBuf, String>>>,
    /// Set when the decoder reports the duration.
    trim: Option<Trim>,
    mix: Vec<TrackMix>,
    sliders: Vec<Entity<SliderState>>,
    source_format: Format,
    format: Format,
    drag: Option<Handle>,
    /// Stops the loader work.
    cancel: Arc<AtomicBool>,
    _subs: Vec<Subscription>,
    _load: Task<()>,
}

impl Drop for Editor {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Editor {
    fn tracks_changed(&self) -> bool {
        self.mix.iter().any(TrackMix::is_changed)
    }

    /// Estimated size of the saved file.
    fn estimate(&self) -> Option<u64> {
        let trim = self.trim?;
        let dropped = match &self.facts {
            Load::Ready(f) => edit::dropped_bps(
                &f.audio
                    .iter()
                    .zip(&self.mix)
                    .map(|(t, m)| (t.bitrate, *m))
                    .collect::<Vec<_>>(),
            ),
            _ => 0,
        };
        Some(edit::estimate_bytes(
            self.bytes,
            trim.duration(),
            trim.length(),
            dropped,
        ))
    }
}

pub struct Stage {
    clip: Option<StageClip>,
    hint: EmptyHint,
    phase: Phase,
    decoder: Option<Decoder>,
    info: Option<VideoInfo>,
    generation: u64,
    /// A seek waits for its first frame.
    seeking: bool,
    playing: bool,
    /// Wall time and media time at the last play or resync.
    clock: Option<(Instant, Duration)>,
    position: Duration,
    ended: bool,
    current: Option<VideoFrame>,
    current_drawn: bool,
    next: Option<VideoFrame>,
    /// Images to remove from the GPU atlas after they left the screen.
    retired: Vec<(Arc<RenderImage>, u8)>,
    stats: PlayStats,
    scrub_bounds: Rc<Cell<Bounds<Pixels>>>,
    scrubbing: bool,
    /// The picture area on screen, and the size last sent to the decoder.
    picture_bounds: Rc<Cell<Bounds<Pixels>>>,
    picture_px: (u32, u32),
    bench: Option<Bench>,
    cache_dir: PathBuf,
    socket: PathBuf,
    editor: Option<Editor>,
    tab: DeckTab,
    strip_bounds: Rc<Cell<Bounds<Pixels>>>,
    job: Option<Job>,
    daemon_running: bool,
    shrink_open: bool,
    shrink_input: Option<Entity<InputState>>,
    shrink_error: Option<String>,
    snack: Option<Snack>,
    snack_id: u64,
    cloud: CloudPaths,
    upload_open: bool,
    remotes: UploadRemotes,
    share_expiry: revry_cloud::Expiry,
    /// Counters that key the reveal animations: each new editor, tab
    /// change and job replays its fade.
    editor_seq: u64,
    tab_seq: u64,
    job_seq: u64,
    _input_subs: Vec<Subscription>,
}

impl EventEmitter<StageEvent> for Stage {}

impl Stage {
    /// `cache_dir` holds the strip frames; `socket` is the daemon socket
    /// for Shrink; `cloud` finds rclone for Upload.
    pub fn new(hint: EmptyHint, cache_dir: PathBuf, socket: PathBuf, cloud: CloudPaths) -> Self {
        Self {
            clip: None,
            hint,
            phase: Phase::Empty,
            decoder: None,
            info: None,
            generation: 0,
            seeking: false,
            playing: false,
            clock: None,
            position: Duration::ZERO,
            ended: false,
            current: None,
            current_drawn: false,
            next: None,
            retired: Vec::new(),
            stats: PlayStats::default(),
            scrub_bounds: Rc::default(),
            scrubbing: false,
            picture_bounds: Rc::default(),
            picture_px: (0, 0),
            bench: None,
            cache_dir,
            socket,
            editor: None,
            tab: DeckTab::Trim,
            strip_bounds: Rc::default(),
            job: None,
            daemon_running: false,
            shrink_open: false,
            shrink_input: None,
            shrink_error: None,
            snack: None,
            snack_id: 0,
            cloud,
            upload_open: false,
            remotes: UploadRemotes::Loading,
            share_expiry: revry_cloud::Expiry::Hours24,
            editor_seq: 0,
            tab_seq: 0,
            job_seq: 0,
            _input_subs: Vec::new(),
        }
    }

    pub fn clip(&self) -> Option<&StageClip> {
        self.clip.as_ref()
    }

    /// The source clip path of the active Save, Shrink, or Upload job.
    pub fn job_source(&self) -> Option<&std::path::Path> {
        self.job.as_ref().map(|j| j.source.as_path())
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// The first frame is on screen.
    pub fn is_ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    pub fn stats(&self) -> PlayStats {
        self.stats
    }

    pub fn position(&self) -> Duration {
        self.position
    }

    pub fn trim(&self) -> Option<Trim> {
        self.editor.as_ref().and_then(|e| e.trim)
    }

    pub fn tab(&self) -> DeckTab {
        self.tab
    }

    pub fn shrink_open(&self) -> bool {
        self.shrink_open
    }

    pub fn set_hint(&mut self, hint: EmptyHint, cx: &mut Context<Self>) {
        if self.hint != hint {
            self.hint = hint;
            cx.notify();
        }
    }

    /// The daemon answers: Shrink can run.
    pub fn set_daemon_running(&mut self, running: bool, cx: &mut Context<Self>) {
        if self.daemon_running != running {
            self.daemon_running = running;
            if !running {
                self.shrink_open = false;
            }
            cx.notify();
        }
    }

    /// Play the clip for `length`, print the counters and quit.
    pub fn start_bench(&mut self, length: Duration) {
        self.bench = Some(Bench {
            length,
            started: None,
        });
    }

    /// Open a clip, paused at its first frame. The same clip keeps its state.
    pub fn open(&mut self, clip: StageClip, cx: &mut Context<Self>) {
        if self.clip.as_ref().is_some_and(|c| c.path == clip.path) {
            self.clip = Some(clip);
            cx.notify();
            return;
        }
        self.close_decoder();
        let max = if self.picture_px.0 > 0 {
            self.picture_px
        } else {
            size::PICTURE_MAX_PX
        };
        self.decoder = Some(Decoder::open(clip.path.clone(), max, self.generation));
        self.picture_px = max;
        self.editor = Some(self.new_editor(&clip.path, cx));
        self.editor_seq += 1;
        self.clip = Some(clip);
        self.phase = Phase::Opening {
            since: Instant::now(),
        };
        self.seeking = true;
        self.playing = self.bench.is_some();
        self.position = Duration::ZERO;
        self.stats = PlayStats::default();
        self.shrink_open = false;
        self.shrink_error = None;
        self.upload_open = false;
        cx.notify();
    }

    fn new_editor(&self, path: &std::path::Path, cx: &mut Context<Self>) -> Editor {
        let meta = std::fs::metadata(path).ok();
        let bytes = meta.as_ref().map_or(0, |m| m.len());
        let clip = Clip {
            path: path.to_path_buf(),
            title: String::new(),
            bytes,
            modified: meta
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH),
        };
        let outs = crate::thumbs::strip_paths(&self.cache_dir, &clip, size::STRIP_COUNT);
        let cancel = Arc::new(AtomicBool::new(false));
        // FFmpeg runs on the background executor: audio facts, keyframes,
        // then the strip frames. A new clip drops this task with the old
        // editor, so a result never reaches the wrong editor.
        let load = {
            let (path, cancel) = (path.to_path_buf(), cancel.clone());
            cx.spawn(async move |this, cx| {
                let bg = cx.background_executor().clone();
                let p = path.clone();
                let facts = bg
                    .spawn(async move { media::clip_facts(&p).map_err(|e| e.0) })
                    .await;
                if this
                    .update(cx, |this, cx| this.on_loaded(Loaded::Facts(facts), cx))
                    .is_err()
                {
                    return;
                }
                // Without keyframes, In stays where the user puts it and
                // the export snaps it.
                let (p, c) = (path.clone(), cancel.clone());
                let keys = bg
                    .spawn(async move { media::keyframes(&p, &c).unwrap_or_default() })
                    .await;
                if this
                    .update(cx, |this, cx| this.on_loaded(Loaded::Keyframes(keys), cx))
                    .is_err()
                {
                    return;
                }
                let frames = bg
                    .spawn(async move {
                        let mut frames = Vec::new();
                        let _ = media::strip(&path, &outs, size::STRIP_PX, &cancel, &mut |n, r| {
                            frames.push((n, r.map_err(|e| e.0)));
                        });
                        frames
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    for (n, r) in frames {
                        this.on_loaded(Loaded::Strip(n, r), cx);
                    }
                });
            })
        };
        let format = Format::from_path(path);
        Editor {
            bytes,
            facts: Load::Loading,
            keyframes: Vec::new(),
            strip: vec![None; size::STRIP_COUNT],
            trim: None,
            mix: Vec::new(),
            sliders: Vec::new(),
            source_format: format,
            format,
            drag: None,
            cancel,
            _subs: Vec::new(),
            _load: load,
        }
    }

    fn on_loaded(&mut self, msg: Loaded, cx: &mut Context<Self>) {
        let Some(ed) = self.editor.as_mut() else {
            return;
        };
        match msg {
            Loaded::Facts(Ok(facts)) => {
                let mut subs = Vec::new();
                let mut sliders = Vec::new();
                for ix in 0..facts.audio.len() {
                    let slider = cx.new(|_| {
                        SliderState::new()
                            .min(0.0)
                            .max(MAX_GAIN * 100.0)
                            .step(1.0)
                            .default_value(100.0)
                    });
                    subs.push(cx.subscribe(&slider, move |this, _, ev: &SliderEvent, cx| {
                        let (SliderEvent::Change(v) | SliderEvent::Release(v)) = ev;
                        this.set_gain(ix, v.start() / 100.0, cx);
                    }));
                    sliders.push(slider);
                }
                let ed = self.editor.as_mut().expect("checked above");
                ed.mix = vec![TrackMix::default(); facts.audio.len()];
                ed.sliders = sliders;
                ed._subs = subs;
                ed.facts = Load::Ready(facts);
            }
            Loaded::Facts(Err(e)) => ed.facts = Load::Failed(e),
            Loaded::Keyframes(keys) => {
                ed.keyframes = keys;
                // An In that was set before the keyframes came snaps now.
                if let Some(trim) = &mut ed.trim {
                    trim.set_start(edit::snap_back(&ed.keyframes, trim.start()));
                }
            }
            Loaded::Strip(n, result) => {
                if let Some(slot) = ed.strip.get_mut(n) {
                    *slot = Some(result);
                }
            }
        }
        cx.notify();
    }

    /// Close the clip (it left the library).
    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.close_decoder();
        self.clip = None;
        self.editor = None;
        self.phase = Phase::Empty;
        self.shrink_open = false;
        self.upload_open = false;
        cx.notify();
    }

    fn close_decoder(&mut self) {
        self.decoder = None;
        self.info = None;
        self.generation += 1;
        self.playing = false;
        self.clock = None;
        self.ended = false;
        self.seeking = false;
        for frame in [self.current.take(), self.next.take()]
            .into_iter()
            .flatten()
        {
            self.retired.push((frame.image, 0));
        }
    }

    fn duration(&self) -> Duration {
        self.info.map_or(Duration::ZERO, |i| i.duration)
    }

    fn media_now(&self) -> Duration {
        match (self.playing, self.clock) {
            (true, Some((wall, media))) => (media + wall.elapsed()).min(self.duration()),
            _ => self.position,
        }
    }

    /// The range that playback loops in: only a real trim, not the whole
    /// clip.
    fn loop_range(&self) -> Option<Trim> {
        self.trim()
            .filter(|t| !t.is_full() && !t.length().is_zero())
    }

    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.decoder.is_none() || matches!(self.phase, Phase::Failed(_)) {
            return;
        }
        if self.playing {
            self.position = self.media_now();
            self.playing = false;
            self.clock = None;
        } else {
            if let Some(range) = self.loop_range() {
                let to = range.wrap(self.position);
                if to != self.position {
                    self.seek_to(to);
                }
            } else if self.ended && self.position + Duration::from_millis(50) >= self.duration() {
                self.seek_to(Duration::ZERO);
            }
            self.playing = true;
            self.clock = Some((Instant::now(), self.position));
        }
        cx.notify();
    }

    /// Seek by `step` back or forward.
    pub fn seek_by(&mut self, back: bool, step: Duration, cx: &mut Context<Self>) {
        let to = edit::step(self.media_now(), back, step, self.duration());
        self.seek(to, cx);
    }

    pub fn seek(&mut self, to: Duration, cx: &mut Context<Self>) {
        self.seek_to(to);
        cx.notify();
    }

    fn seek_to(&mut self, to: Duration) {
        let Some(decoder) = &self.decoder else {
            return;
        };
        let to = to.min(self.duration());
        self.generation += 1;
        decoder.seek(to, self.generation);
        self.seeking = true;
        self.ended = false;
        self.position = to;
        if self.playing {
            self.clock = Some((Instant::now(), to));
        }
        if let Some(next) = self.next.take() {
            self.retired.push((next.image, 0));
        }
    }

    /// The I key: In at the playhead, back to the keyframe before it.
    pub fn mark_in(&mut self, cx: &mut Context<Self>) {
        let now = self.media_now();
        if let Some(ed) = self.editor.as_mut()
            && let Some(trim) = &mut ed.trim
        {
            trim.mark_in(edit::snap_back(&ed.keyframes, now));
            cx.notify();
        }
    }

    /// The O key: Out at the playhead.
    pub fn mark_out(&mut self, cx: &mut Context<Self>) {
        let now = self.media_now();
        if let Some(trim) = self.editor.as_mut().and_then(|e| e.trim.as_mut()) {
            trim.mark_out(now);
            cx.notify();
        }
    }

    pub fn set_tab(&mut self, tab: DeckTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            self.tab_seq += 1;
            cx.notify();
        }
    }

    pub fn toggle_format(&mut self, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        if let Some(ed) = self.editor.as_mut() {
            ed.format = match ed.format {
                Format::Mkv => Format::Mp4,
                Format::Mp4 => Format::Mkv,
            };
            cx.notify();
        }
    }

    pub fn set_format(&mut self, format: Format, cx: &mut Context<Self>) {
        if let Some(ed) = self.editor.as_mut() {
            ed.format = format;
            cx.notify();
        }
    }

    /// Mute or unmute audio track `ix` (0-based).
    pub fn toggle_mute(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(mix) = self.editor.as_mut().and_then(|e| e.mix.get_mut(ix)) {
            mix.muted = !mix.muted;
            cx.notify();
        }
    }

    fn set_gain(&mut self, ix: usize, gain: f32, cx: &mut Context<Self>) {
        if let Some(mix) = self.editor.as_mut().and_then(|e| e.mix.get_mut(ix)) {
            mix.gain = gain.clamp(0.0, MAX_GAIN);
            cx.notify();
        }
    }

    fn save_facts(&self) -> SaveFacts {
        let ed = self.editor.as_ref();
        let trim = ed.and_then(|e| e.trim);
        SaveFacts {
            ready: self.phase == Phase::Ready && trim.is_some(),
            failed: matches!(self.phase, Phase::Failed(_)),
            busy: self.job.is_some(),
            trimmed: trim.is_some_and(|t| !t.is_full()),
            empty_range: trim.is_some_and(|t| t.length().is_zero()),
            tracks_changed: ed.is_some_and(Editor::tracks_changed),
            format_changed: ed.is_some_and(|e| e.format != e.source_format),
        }
    }

    /// Why Save cannot run now, or `None`.
    pub fn save_block(&self) -> Option<SaveBlock> {
        edit::save_block(self.save_facts())
    }

    /// Why Shrink cannot run now, or `None`.
    pub fn shrink_block(&self) -> Option<&'static str> {
        if self.phase != Phase::Ready {
            Some("The clip is still opening.")
        } else if !self.daemon_running {
            Some("The daemon runs Shrink. Start it in the sidebar.")
        } else if self.job.is_some() {
            Some("Wait until the current save, shrink or upload ends.")
        } else {
            None
        }
    }

    pub fn open_shrink(&mut self, cx: &mut Context<Self>) {
        if self.shrink_block().is_none() {
            self.shrink_open = true;
            self.upload_open = false;
            self.shrink_error = None;
            cx.notify();
        }
    }

    /// Escape: cancel the running job, else close the popover or the
    /// message.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = &self.job {
            job.cancel();
        } else if self.shrink_open {
            self.shrink_open = false;
        } else if self.upload_open {
            self.upload_open = false;
        } else {
            self.snack = None;
        }
        cx.notify();
    }

    /// Take decoder events and pick the frame to show now.
    fn advance(&mut self) {
        if self.decoder.is_none() {
            return;
        }
        loop {
            let event = match self.next.take() {
                Some(frame) => DecoderEvent::Frame(frame),
                None => match self.decoder.as_ref().and_then(Decoder::try_next) {
                    Some(event) => event,
                    None => break,
                },
            };
            match event {
                DecoderEvent::Opened(info) => {
                    self.info = Some(info);
                    if let Some(ed) = self.editor.as_mut() {
                        ed.trim.get_or_insert(Trim::new(info.duration));
                    }
                }
                DecoderEvent::Failed(msg) => {
                    self.phase = Phase::Failed(msg);
                    self.playing = false;
                    break;
                }
                DecoderEvent::End(generation) => {
                    if generation == self.generation {
                        self.ended = true;
                        self.seeking = false;
                    }
                }
                DecoderEvent::Frame(frame) if frame.generation != self.generation => {
                    self.retired.push((frame.image, 0));
                }
                DecoderEvent::Frame(frame) => {
                    if self.seeking {
                        // The first frame after open or seek shows at once.
                        self.seeking = false;
                        self.phase = Phase::Ready;
                        if self.playing {
                            self.clock = Some((Instant::now(), frame.pts));
                        }
                        self.position = frame.pts;
                        self.show(frame);
                    } else if self.playing && frame.pts <= self.media_now() {
                        self.show(frame);
                    } else {
                        self.next = Some(frame);
                        break;
                    }
                }
            }
        }
        if self.playing {
            let now = self.media_now();
            self.position = now;
            if let Some(range) = self.loop_range() {
                if !self.seeking && now >= range.end() {
                    self.seek_to(range.start());
                }
            } else if self.ended && self.next.is_none() && now >= self.duration() {
                self.playing = false;
                self.clock = None;
            }
        }
    }

    fn show(&mut self, frame: VideoFrame) {
        if let Some(old) = self.current.replace(frame) {
            if !self.current_drawn {
                self.stats.dropped += 1;
            }
            self.retired.push((old.image, 0));
        }
        self.current_drawn = false;
    }

    /// Send the picture size on screen to the decoder, so it scales each
    /// frame to what the screen shows and not more.
    fn fit_decoder(&mut self, window: &Window) {
        let Some(decoder) = &self.decoder else {
            return;
        };
        let b = self.picture_bounds.get();
        let scale = window.scale_factor();
        let px = |v: Pixels| (v.as_f32() * scale).round().max(0.0) as u32;
        let (w, h) = (px(b.size.width), px(b.size.height));
        if w < 2 || h < 2 {
            return;
        }
        let want = (w.min(size::PICTURE_MAX_PX.0), h.min(size::PICTURE_MAX_PX.1));
        let (old_w, old_h) = self.picture_px;
        if want.0.abs_diff(old_w) > RESIZE_SLACK || want.1.abs_diff(old_h) > RESIZE_SLACK {
            self.picture_px = want;
            decoder.resize(want);
        }
    }

    /// Remove images from the atlas two frames after they left the screen,
    /// so a frame in flight never loses its texture.
    fn release(&mut self, window: &mut Window) {
        for entry in &mut self.retired {
            entry.1 += 1;
        }
        let (old, keep): (Vec<_>, Vec<_>) = self.retired.drain(..).partition(|(_, age)| *age > 2);
        self.retired = keep;
        for (image, _) in old {
            let _ = window.drop_image(image);
        }
    }

    fn bench_tick(&mut self, cx: &mut Context<Self>) {
        let Some(bench) = &mut self.bench else {
            return;
        };
        if self.phase != Phase::Ready {
            return;
        }
        let Some((start, cpu0)) = bench.started else {
            bench.started = Some((Instant::now(), cpu_seconds()));
            self.stats = PlayStats::default();
            return;
        };
        let wall = start.elapsed();
        if wall < bench.length && self.playing {
            return;
        }
        let cpu = cpu_seconds() - cpu0;
        let secs = wall.as_secs_f64();
        let fps = self.stats.presented as f64 / secs;
        let decoder = self
            .info
            .and_then(|i| i.hw)
            .map_or("CPU", media::HwDecode::label);
        let (w, h) = self.current.as_ref().map_or((0, 0), |f| {
            let s = f.image.size(0);
            (s.width.0, s.height.0)
        });
        println!(
            "bench: {secs:.1} s, presented {} ({fps:.1} fps), dropped {}, cpu {:.1} % of one core, \
             decoder {decoder}, picture {w}x{h}",
            self.stats.presented,
            self.stats.dropped,
            cpu / secs * 100.0
        );
        self.bench = None;
        cx.quit();
    }

    fn fraction_at(&self, x: Pixels) -> f32 {
        let b = self.scrub_bounds.get();
        let w = b.size.width.as_f32();
        if w <= 0.0 {
            return 0.0;
        }
        ((x - b.origin.x).as_f32() / w).clamp(0.0, 1.0)
    }

    fn scrub_to(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let to = self.duration().mul_f32(self.fraction_at(x));
        // Skip seeks that do not move by one frame at 60 fps.
        if to.abs_diff(self.position) >= Duration::from_millis(16) || !self.scrubbing {
            self.seek(to, cx);
        }
    }

    fn render_picture(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let opening_long =
            matches!(self.phase, Phase::Opening { since } if since.elapsed() >= PROGRESS_DELAY);
        let bounds = self.picture_bounds.clone();
        div()
            .id("stage-picture")
            .flex_1()
            .min_h_0()
            .relative()
            .bg(look.c(|p| p.stage))
            .child(
                canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .when_some(self.current.as_ref(), |el, frame| {
                el.child(
                    img(frame.image.clone())
                        .id("video-frame")
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
            })
            .when(opening_long, |el| {
                el.child(
                    div()
                        .id("stage-loading")
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Spinner::new().large().color(look.c(|p| p.focus))),
                )
            })
            // The message sits over the picture, so it never covers the
            // deck.
            .children(self.render_snack(look, cx))
    }

    fn render_message(&self, look: &Look) -> impl IntoElement {
        let body = match (&self.phase, &self.hint) {
            (Phase::Failed(msg), _) => {
                let name = self
                    .clip
                    .as_ref()
                    .map_or_else(String::new, |c| c.title.to_string());
                message(
                    format!("Cannot play {name}"),
                    format!(
                        "FFmpeg: {msg}. The file may be cut short or still being written. \
                         Open the clip folder and check the file."
                    ),
                    look,
                )
                .id("stage-error")
                .into_any_element()
            }
            (_, EmptyHint::NoClips { hotkey }) => v_flex()
                .id("stage-empty")
                .gap(space::MD)
                .items_center()
                .child(message(
                    "No clips yet",
                    "Revry keeps the last moments in a replay buffer. Save one when \
                     something good happens.",
                    look,
                ))
                .child(key_hint("Press", hotkey, "to save a clip", look))
                .test_support()
                .into_any_element(),
            (_, EmptyHint::PickClip) => v_flex()
                .id("stage-pick")
                .gap(space::MD)
                .items_center()
                .child(message(
                    "Pick a clip",
                    "Select a clip in the library to watch it here.",
                    look,
                ))
                .child(key_hint("Browse with", "Up", "and", look).child(keycap("Down", look)))
                .test_support()
                .into_any_element(),
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .p(space::XL)
            .child(body)
    }

    fn render_transport(&self, look: &Look, cx: &mut Context<Self>) -> impl IntoElement {
        let duration = self.duration();
        let now = self.position;
        let ready = self.phase == Phase::Ready;
        let fraction = if duration.is_zero() {
            0.0
        } else {
            (now.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0)
        };
        let (icon, label) = if self.playing {
            (IconName::Pause, "Pause (Space)")
        } else {
            (IconName::Play, "Play (Space)")
        };
        h_flex()
            .id("transport")
            .flex_shrink_0()
            .h(size::BAR)
            .px(space::MD)
            .gap(space::MD)
            .bg(look.c(|p| p.panel))
            .border_t_1()
            .border_color(look.c(|p| p.border))
            .child(
                Button::new("play")
                    .ghost()
                    .icon(icon)
                    .tooltip(label)
                    .disabled(!ready)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx))),
            )
            .child(
                h_flex()
                    .id("timecode")
                    .flex_shrink_0()
                    .w(size::READOUT_W)
                    .font_family(look.mono_font())
                    .text_size(text::READOUT)
                    .child(
                        div()
                            .text_color(look.c(|p| p.text))
                            .child(format_timecode(now)),
                    )
                    .child(
                        div()
                            .text_color(look.c(|p| p.text_muted))
                            .child(format!(" / {}", format_timecode(duration))),
                    ),
            )
            .child(self.render_scrub(fraction, duration, ready, look, cx))
    }

    fn render_scrub(
        &self,
        fraction: f32,
        duration: Duration,
        ready: bool,
        look: &Look,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let bounds = self.scrub_bounds.clone();
        let (major, minor) = tick_steps(duration);
        let secs = duration.as_secs_f32();
        let ticks: Vec<(f32, bool)> = if secs > 0.0 && minor > 0.0 {
            let count = (secs / minor).floor() as u32;
            (0..=count)
                .map(|n| {
                    let t = n as f32 * minor;
                    (t / secs, (t % major).abs() < 1e-3)
                })
                .collect()
        } else {
            Vec::new()
        };
        div()
            .id("scrub")
            .flex_1()
            .h(size::SCRUB)
            .relative()
            .when(ready, |el| {
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                        this.scrubbing = true;
                        this.scrub_to(ev.position.x, cx);
                    }),
                )
                .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                    if this.scrubbing && ev.pressed_button == Some(MouseButton::Left) {
                        this.scrub_to(ev.position.x, cx);
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| this.scrubbing = false),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| this.scrubbing = false),
                )
            })
            .child(
                canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            // The track: one hairline across the middle.
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(relative(0.5))
                    .h(size::HAIRLINE)
                    .bg(look.c(|p| p.tick)),
            )
            .children(ticks.into_iter().map(|(at, is_major)| {
                div()
                    .absolute()
                    .bottom_0()
                    .left(relative(at))
                    .w(size::HAIRLINE)
                    .h(if is_major {
                        size::TICK_MAJOR
                    } else {
                        size::TICK_MINOR
                    })
                    .bg(look.c(|p| p.tick))
            }))
            // The playhead: Signal Vermilion, like the playhead line on the
            // thumbnail strip.
            .when(ready, |el| {
                el.child(
                    div()
                        .id("playhead")
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(relative(fraction))
                        .w(size::PLAYHEAD_W)
                        .bg(look.c(|p| p.signal)),
                )
            })
    }
}

/// Fade `el` in with the Reveal role. A new `id` replays the fade. With
/// reduced motion the fade stays (it does not move content).
pub(crate) fn reveal<E>(el: E, id: impl Into<ElementId>, cx: &App) -> AnyElement
where
    E: IntoElement + Styled + 'static,
{
    let motion = Motion::Reveal.duration(cx.reduce_motion());
    if motion.is_zero() {
        return el.into_any_element();
    }
    el.with_animation(
        id,
        Animation::new(motion).with_easing(Motion::ease),
        |el, t| el.opacity(t),
    )
    .into_any_element()
}

/// Tick spacing in seconds (major, minor) for a clip length: about 10 to
/// 30 minor ticks.
pub fn tick_steps(duration: Duration) -> (f32, f32) {
    let secs = duration.as_secs_f32();
    for (major, minor) in [
        (5.0, 1.0),
        (10.0, 2.0),
        (30.0, 5.0),
        (60.0, 10.0),
        (300.0, 60.0),
    ] {
        if secs / minor <= 40.0 {
            return (major, minor);
        }
    }
    (600.0, 120.0)
}

/// CPU time of this process (all threads), in seconds.
fn cpu_seconds() -> f64 {
    // SAFETY: `getrusage` writes into the zeroed struct that we own.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(usage.ru_utime) + tv(usage.ru_stime)
}

impl Render for Stage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.advance();
        self.release(window);
        self.fit_decoder(window);
        self.bench_tick(cx);
        self.ensure_shrink_input(window, cx);
        let live = self.playing
            || self.seeking
            || matches!(self.phase, Phase::Opening { .. })
            || !self.retired.is_empty();
        if self.decoder.is_some() && live {
            window.request_animation_frame();
        }
        if self.current.is_some() && !self.current_drawn {
            self.current_drawn = true;
            self.stats.presented += 1;
        }
        let look = *Look::global(cx);
        let has_clip = self.clip.is_some();
        let failed = matches!(self.phase, Phase::Failed(_));
        let title = self.clip.as_ref().map(|clip| {
            h_flex()
                .id("stage-title")
                .flex_shrink_0()
                .h(size::BAR)
                .px(space::LG)
                .gap(space::MD)
                .bg(look.c(|p| p.panel))
                .border_b_1()
                .border_color(look.c(|p| p.border))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(space::MD)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(text::BODY)
                                .text_color(look.c(|p| p.text))
                                .child(clip.title.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(look.mono_font())
                                .text_size(text::DETAIL)
                                .text_color(look.c(|p| p.text_muted))
                                .child(clip.detail.clone()),
                        ),
                )
        });
        v_flex()
            .id("stage")
            .size_full()
            .relative()
            .bg(look.c(|p| p.canvas))
            .when_some(title, |el, title| {
                el.child(title.child(self.render_actions(&look, cx)))
            })
            .map(|el| {
                if has_clip && !failed {
                    el.child(self.render_picture(&look, cx))
                        .child(self.render_transport(&look, cx))
                        .child(self.render_deck(&look, cx))
                } else {
                    el.child(self.render_message(&look))
                        .children(self.render_snack(&look, cx))
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_steps_scale_with_length() {
        assert_eq!(tick_steps(Duration::from_secs(30)), (5.0, 1.0));
        assert_eq!(tick_steps(Duration::from_secs(60)), (10.0, 2.0));
        assert_eq!(tick_steps(Duration::from_secs(120)), (30.0, 5.0));
        assert_eq!(tick_steps(Duration::from_secs(3600)), (600.0, 120.0));
    }
}
