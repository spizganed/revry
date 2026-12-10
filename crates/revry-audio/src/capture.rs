//! PipeWire registry watcher and per-node capture streams (Linux).
//!
//! One thread owns the PipeWire main loop. It watches the registry for
//! audio nodes and the `default` metadata for the default source. After
//! each change it plans the captures again (`Graph::plan`) and opens or
//! closes capture streams to match. Each capture stream sends its samples
//! as [`AudioChunk`] values to the caller.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use pipewire as pw;
use pw::metadata::{Metadata, MetadataListener};
use pw::node::{Node, NodeListener};
use pw::properties::properties;
use pw::spa;
use pw::spa::pod::Pod;
use pw::types::ObjectType;

use crate::graph::{CaptureTarget, Graph, NodeInfo, parse_default_source};
use crate::mixer::{CHANNELS, SAMPLE_RATE};
use crate::monotonic_ns;
use crate::rules::{RoutingRules, Track};

/// Samples of one captured node.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    /// Global id of the captured node. Use it as the mixer source id.
    pub node_id: u32,
    pub track: Track,
    /// Time of the first frame on `CLOCK_MONOTONIC`.
    pub pts_ns: i64,
    /// Interleaved F32 stereo at 48 kHz.
    pub samples: Vec<f32>,
}

/// Audio capture error.
#[derive(Debug)]
pub enum AudioError {
    PipeWire(String),
    /// The capture thread stopped before it was ready.
    Thread,
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PipeWire(m) => write!(f, "pipewire: {m}"),
            Self::Thread => write!(f, "audio capture thread stopped"),
        }
    }
}

impl std::error::Error for AudioError {}

impl From<pw::Error> for AudioError {
    fn from(e: pw::Error) -> Self {
        Self::PipeWire(e.to_string())
    }
}

enum Cmd {
    Stop,
    Focus(Option<String>),
    Rules(RoutingRules),
}

/// Running audio capture. Drop or `stop` ends it.
pub struct AudioCapture {
    cmd: pw::channel::Sender<Cmd>,
    thread: Option<JoinHandle<()>>,
    nodes: Arc<Mutex<Vec<NodeInfo>>>,
}

impl AudioCapture {
    /// Connect to PipeWire and start to capture. Chunks go to `chunks`.
    /// When `chunks` is full, new chunks are dropped (the PipeWire thread
    /// never blocks).
    pub fn start(rules: RoutingRules, chunks: SyncSender<AudioChunk>) -> Result<Self, AudioError> {
        let nodes = Arc::new(Mutex::new(Vec::new()));
        let (ready_tx, ready_rx) = mpsc::channel();
        let shared = nodes.clone();
        let thread = std::thread::Builder::new()
            .name("revry-audio".into())
            .spawn(move || {
                if let Err(e) = run(rules, chunks, shared, &ready_tx) {
                    log::error!("audio capture: {e}");
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|_| AudioError::Thread)?;
        let cmd = wait_ready(&ready_rx)?;
        Ok(Self {
            cmd,
            thread: Some(thread),
            nodes,
        })
    }

    /// Set the focused app (process binary or application name). The
    /// routing runs again.
    pub fn set_focus(&self, app: Option<String>) {
        let _ = self.cmd.send(Cmd::Focus(app));
    }

    /// Replace the routing rules. The routing runs again.
    pub fn set_rules(&self, rules: RoutingRules) {
        let _ = self.cmd.send(Cmd::Rules(rules));
    }

    /// `true` while the capture thread runs. The thread stops by itself
    /// when the PipeWire connection fails (for example a PipeWire restart).
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// The audio output streams and sources that PipeWire has now.
    pub fn nodes(&self) -> Vec<NodeInfo> {
        self.nodes.lock().map(|n| n.clone()).unwrap_or_default()
    }

    /// Stop the capture and wait for the thread.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let _ = self.cmd.send(Cmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.shutdown();
    }
}

type Ready = mpsc::Sender<Result<pw::channel::Sender<Cmd>, AudioError>>;

fn wait_ready(
    rx: &Receiver<Result<pw::channel::Sender<Cmd>, AudioError>>,
) -> Result<pw::channel::Sender<Cmd>, AudioError> {
    rx.recv().map_err(|_| AudioError::Thread)?
}

/// One open capture stream.
struct Capture {
    target: CaptureTarget,
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<StreamData>,
}

struct StreamData {
    node_id: u32,
    track: Track,
    chunks: SyncSender<AudioChunk>,
    dropped: u64,
}

struct State {
    core: pw::core::CoreRc,
    graph: Graph,
    rules: RoutingRules,
    focus: Option<String>,
    /// Bound audio nodes. The proxy must live to get info events.
    node_proxies: HashMap<u32, (Node, NodeListener)>,
    metadata: Option<(u32, Metadata, MetadataListener)>,
    captures: HashMap<u32, Capture>,
    chunks: SyncSender<AudioChunk>,
    nodes_out: Arc<Mutex<Vec<NodeInfo>>>,
}

impl State {
    /// Open and close streams to match the plan.
    fn reconcile(&mut self) {
        let plan = self.graph.plan(&self.rules, self.focus.as_deref());
        self.captures
            .retain(|id, c| plan.iter().any(|t| t.id == *id && *t == c.target));
        for t in plan {
            if self.captures.contains_key(&t.id) {
                continue;
            }
            match open_capture(&self.core, &t, self.chunks.clone()) {
                Ok(c) => {
                    log::info!(
                        "audio: capture node {} (serial {}) -> {:?}",
                        t.id,
                        t.serial,
                        t.track
                    );
                    self.captures.insert(t.id, c);
                }
                Err(e) => log::warn!("audio: cannot capture node {}: {e}", t.id),
            }
        }
        if let Ok(mut n) = self.nodes_out.lock() {
            *n = self.graph.nodes();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}

fn run(
    rules: RoutingRules,
    chunks: SyncSender<AudioChunk>,
    nodes_out: Arc<Mutex<Vec<NodeInfo>>>,
    ready: &Ready,
) -> Result<(), AudioError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;

    // An error on the core object means that the connection is gone (for
    // example PipeWire restarted). The thread then ends with the error.
    let core_error: Rc<RefCell<Option<String>>> = Rc::default();
    let (err_slot, err_quit) = (core_error.clone(), mainloop.clone());
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, res, message| {
            if id == pw::core::PW_ID_CORE {
                *err_slot.borrow_mut() = Some(format!("{message} ({res})"));
                err_quit.quit();
            }
        })
        .register();

    let state = Rc::new(RefCell::new(State {
        core: core.clone(),
        graph: Graph::default(),
        rules,
        focus: None,
        node_proxies: HashMap::new(),
        metadata: None,
        captures: HashMap::new(),
        chunks,
        nodes_out,
    }));

    let reg_weak = registry.downgrade();
    let st_global = Rc::downgrade(&state);
    let st_remove = Rc::downgrade(&state);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |obj| {
            let (Some(registry), Some(state)) = (reg_weak.upgrade(), st_global.upgrade()) else {
                return;
            };
            let Some(props) = obj.props else { return };
            match obj.type_ {
                ObjectType::Node => {
                    let audio = matches!(
                        props.get("media.class"),
                        Some("Stream/Output/Audio" | "Audio/Source" | "Audio/Source/Virtual")
                    );
                    if !audio {
                        return;
                    }
                    let node: Node = match registry.bind(obj) {
                        Ok(n) => n,
                        Err(e) => return log::warn!("audio: bind node {}: {e}", obj.id),
                    };
                    let listener = node_listener(&node, obj.id, Rc::downgrade(&state));
                    state
                        .borrow_mut()
                        .node_proxies
                        .insert(obj.id, (node, listener));
                }
                ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
                    let meta: Metadata = match registry.bind(obj) {
                        Ok(m) => m,
                        Err(e) => return log::warn!("audio: bind metadata: {e}"),
                    };
                    let listener = metadata_listener(&meta, Rc::downgrade(&state));
                    state.borrow_mut().metadata = Some((obj.id, meta, listener));
                }
                _ => {}
            }
        })
        .global_remove(move |id| {
            let Some(state) = st_remove.upgrade() else {
                return;
            };
            let mut s = state.borrow_mut();
            s.node_proxies.remove(&id);
            if s.metadata.as_ref().is_some_and(|m| m.0 == id) {
                s.metadata = None;
                s.graph.set_default_source(None);
                s.reconcile();
            }
            if s.graph.remove(id) {
                s.reconcile();
            }
        })
        .register();

    let (cmd_tx, cmd_rx) = pw::channel::channel::<Cmd>();
    let quit = mainloop.clone();
    let st_cmd = Rc::downgrade(&state);
    let _attached = cmd_rx.attach(mainloop.loop_(), move |cmd| {
        let Some(state) = st_cmd.upgrade() else {
            return;
        };
        match cmd {
            Cmd::Stop => quit.quit(),
            Cmd::Focus(f) => {
                let mut s = state.borrow_mut();
                s.focus = f;
                s.reconcile();
            }
            Cmd::Rules(r) => {
                let mut s = state.borrow_mut();
                s.rules = r;
                s.reconcile();
            }
        }
    });

    if ready.send(Ok(cmd_tx)).is_err() {
        return Ok(());
    }
    mainloop.run();
    // Close streams and proxies before the core goes away.
    let mut s = state.borrow_mut();
    s.captures.clear();
    s.node_proxies.clear();
    s.metadata = None;
    match core_error.take() {
        Some(e) => Err(AudioError::PipeWire(format!("connection lost: {e}"))),
        None => Ok(()),
    }
}

fn node_listener(node: &Node, id: u32, state: Weak<RefCell<State>>) -> NodeListener {
    node.add_listener_local()
        .info(move |info| {
            let Some(state) = state.upgrade() else { return };
            let Some(props) = info.props() else { return };
            let Some(n) = NodeInfo::from_props(id, |k| props.get(k)) else {
                return;
            };
            let mut s = state.borrow_mut();
            s.graph.upsert(n);
            s.reconcile();
        })
        .register()
}

fn metadata_listener(meta: &Metadata, state: Weak<RefCell<State>>) -> MetadataListener {
    meta.add_listener_local()
        .property(move |_subject, key, _type, value| {
            let Some(state) = state.upgrade() else {
                return 0;
            };
            // A `None` key clears all keys.
            if key.is_none() || key == Some("default.audio.source") {
                let mut s = state.borrow_mut();
                s.graph
                    .set_default_source(value.and_then(parse_default_source));
                s.reconcile();
            }
            0
        })
        .register()
}

/// The EnumFormat pod: F32LE, 48 kHz, stereo FL FR. PipeWire converts the
/// node output to this format.
fn format_pod() -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(CHANNELS as u32);
    let mut pos = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    pos[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    pos[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(pos);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("audio format pod serializes")
    .0
    .into_inner()
}

/// The properties of a capture stream for one node.
///
/// - `target.object` is the node serial. PipeWire then links the output
///   ports of the app stream (or source) to this stream, and only those.
/// - `stream.capture.sink = false`: the target is a stream or a source,
///   not the monitor of a sink.
/// - `node.dont-reconnect`, `node.dont-fallback`, `node.dont-move`: when
///   the target goes away, the session manager must not link this stream
///   to the default source (the microphone) or to another node.
fn stream_props(t: &CaptureTarget) -> pw::properties::PropertiesBox {
    properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::NODE_NAME => format!("revry-audio-{}", t.serial),
        *pw::keys::TARGET_OBJECT => t.serial.to_string(),
        *pw::keys::STREAM_CAPTURE_SINK => "false",
        *pw::keys::NODE_DONT_RECONNECT => "true",
        "node.dont-fallback" => "true",
        "node.dont-move" => "true",
    }
}

fn open_capture(
    core: &pw::core::CoreRc,
    t: &CaptureTarget,
    chunks: SyncSender<AudioChunk>,
) -> Result<Capture, AudioError> {
    let stream = pw::stream::StreamRc::new(core.clone(), "revry-audio", stream_props(t))?;
    let data = StreamData {
        node_id: t.id,
        track: t.track,
        chunks,
        dropped: 0,
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|_, d, _old, new| {
            if let pw::stream::StreamState::Error(msg) = new {
                log::warn!("audio: stream for node {} failed: {msg}", d.node_id);
            }
        })
        .process(on_process)
        .register()?;
    let bytes = format_pod();
    let pod = Pod::from_bytes(&bytes).expect("valid pod");
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut [pod],
    )?;
    Ok(Capture {
        target: t.clone(),
        stream,
        _listener: listener,
    })
}

fn on_process(stream: &pw::stream::Stream, d: &mut StreamData) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
    let Some(bytes) = data.data() else { return };
    let Some(bytes) = bytes.get(offset..offset + size) else {
        return;
    };
    let samples: Vec<f32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    if samples.is_empty() {
        return;
    }
    // The buffer ends now. Its first frame is one buffer length earlier.
    let frames = (samples.len() / CHANNELS) as i64;
    let pts_ns = monotonic_ns() - frames * 1_000_000_000 / i64::from(SAMPLE_RATE);
    let chunk = AudioChunk {
        node_id: d.node_id,
        track: d.track,
        pts_ns,
        samples,
    };
    if let Err(TrySendError::Full(_)) = d.chunks.try_send(chunk) {
        d.dropped += 1;
        if d.dropped.is_power_of_two() {
            log::warn!("audio: consumer is slow, {} chunks dropped", d.dropped);
        }
    }
}
