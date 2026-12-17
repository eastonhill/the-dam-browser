//! The Web Audio rendering graph (Web Audio API 1.1): nodes, connections,
//! parameters and the render loop, in render quanta of 128 frames.
//!
//! The graph knows nothing of scripts. `webaudio_js.rs` owns graphs (one per
//! `BaseAudioContext`), turns script calls into the methods here, renders
//! offline contexts in one go and real-time ones on a thread of their own
//! that feeds the audio output (`audio.rs`); `webaudio.js` is the script
//! side (the interfaces, validation, events).
//!
//! Each quantum every live node is processed once, in an order where a
//! node comes after the nodes feeding its inputs and its parameters
//! ([`Graph::compute_order`]). A cycle must contain a `DelayNode`: that
//! delay is split, its output read before anything else and its input
//! written after everything else, with the delay held to at least one
//! quantum (spec "DelayNode", "Processing"). A cycle without a delay has
//! the connection that closes it ignored.

pub mod decode;
pub mod dsp;
pub mod param;

use dsp::{BiquadType, Coefs, WaveTables};
use param::Param;
use std::sync::Arc;

/// Frames in a render quantum.
pub const QUANTUM: usize = 128;

pub type Block = [f32; QUANTUM];
/// The channels of one input or output for one quantum.
pub type Bus = Vec<Block>;

const SILENT: Block = [0.0; QUANTUM];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CountMode {
    Max,
    ClampedMax,
    Explicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interp {
    Speakers,
    Discrete,
}

/// Sample data shared by AudioBufferSourceNodes (a copy of an AudioBuffer's
/// channels made when the node acquires it).
#[derive(Debug)]
pub struct AudioData {
    pub rate: f64,
    pub channels: Vec<Vec<f32>>,
}

impl AudioData {
    pub fn len(&self) -> usize {
        self.channels.first().map_or(0, |c| c.len())
    }
}

/// start()/stop() of an AudioScheduledSourceNode, in seconds.
#[derive(Debug, Default, Clone)]
pub struct Sched {
    pub start: Option<f64>,
    pub stop: Option<f64>,
    pub ended: bool,
}

impl Sched {
    fn playing_at(&self, t: f64) -> bool {
        match self.start {
            Some(s) => t >= s && self.stop.is_none_or(|e| t < e),
            None => false,
        }
    }
}

#[derive(Debug)]
pub struct Osc {
    pub sched: Sched,
    pub wave: Arc<WaveTables>,
    /// The built-in sine: computed directly rather than from a table.
    pub sine: bool,
    phase: f64,
    started: bool,
}

#[derive(Debug, Default)]
pub struct BufferSource {
    pub sched: Sched,
    pub buffer: Option<Arc<AudioData>>,
    pub looping: bool,
    pub loop_start: f64,
    pub loop_end: f64,
    pub offset: f64,
    pub duration: f64,
    started: bool,
    entered_loop: bool,
    /// Playhead, in frames of the buffer.
    pos: f64,
    /// Buffer frames played, for `duration`.
    elapsed: f64,
}

#[derive(Debug)]
pub struct Delay {
    max_frames: usize,
    ring: Vec<Vec<f32>>,
    /// Channel count written at each frame of `ring` (0 = unfilled silence).
    ch_ring: Vec<u8>,
    write: usize,
    pub in_cycle: bool,
}

#[derive(Debug)]
pub struct Biquad {
    pub kind: BiquadType,
    state: Vec<[f64; 4]>,
}

#[derive(Debug)]
pub struct Compressor {
    ring: Vec<Vec<f32>>,
    pos: usize,
    detector: f64,
    gain: f64,
    pub reduction: f32,
    pub auto_makeup: bool,
}

#[derive(Debug)]
pub struct Analyser {
    pub fft_size: usize,
    pub min_db: f64,
    pub max_db: f64,
    pub smoothing: f64,
    ring: Vec<f32>,
    pos: usize,
    smoothed: Vec<f64>,
    last_fft: Option<(u64, usize)>,
    db: Vec<f32>,
}

const ANALYSER_RING: usize = 32768;

#[derive(Debug)]
pub struct Shaper {
    pub curve: Option<Vec<f32>>,
}

#[derive(Debug)]
pub struct Iir {
    pub b: Vec<f64>,
    pub a: Vec<f64>,
    state: Vec<(Vec<f64>, Vec<f64>, usize)>,
}

/// A ScriptProcessorNode's buffers: input gathered for the script, output
/// the script made, both `buffer_size` frames per channel.
#[derive(Debug)]
pub struct Script {
    pub buffer_size: usize,
    pub out_channels: usize,
    /// Input frames gathered for the next block.
    pub input: Vec<Vec<f32>>,
    /// Completed input blocks waiting for the script: (playback time, data).
    pub ready: Vec<(f64, Vec<Vec<f32>>)>,
    /// Output blocks from the script, played in order.
    pub output: std::collections::VecDeque<Vec<Vec<f32>>>,
    out_pos: usize,
}

/// ConvolverNode: uniformly partitioned convolution (overlap-save, blocks
/// of one quantum, FFTs of two), so there is no latency.
#[derive(Debug, Default)]
pub struct Convolver {
    /// Per impulse-response channel, the spectrum of each 128-frame part.
    parts: Vec<Vec<(Vec<f64>, Vec<f64>)>>,
    /// Per impulse-response channel, the sum of its absolute values.
    l1: Vec<f64>,
    /// Per input channel: the previous block, and the spectra of the latest
    /// input blocks (newest first).
    history: Vec<(Vec<f64>, std::collections::VecDeque<(Vec<f64>, Vec<f64>, f64)>)>,
}

impl Convolver {
    pub fn set_impulse(&mut self, data: Option<&AudioData>, normalize: bool) {
        self.history.clear();
        self.parts.clear();
        self.l1.clear();
        let Some(d) = data else { return };
        let scale = if normalize { normalization_scale(d) } else { 1.0 };
        let n = 2 * QUANTUM;
        for ch in &d.channels {
            let mut parts = Vec::new();
            for chunk in ch.chunks(QUANTUM) {
                let mut re = vec![0.0; n];
                let mut im = vec![0.0; n];
                for (i, x) in chunk.iter().enumerate() {
                    re[i] = *x as f64 * scale;
                }
                dsp::fft(&mut re, &mut im, false);
                parts.push((re, im));
            }
            self.parts.push(parts);
            self.l1.push(ch.iter().map(|x| (*x as f64 * scale).abs()).sum());
        }
    }

    /// Convolve one block of `input` (channel `c`'s history) with impulse
    /// channel `k`, adding `gain` times the result into `out`.
    fn convolve(&mut self, c: usize, k: usize, out: &mut Block) {
        let n = 2 * QUANTUM;
        let parts = &self.parts[k];
        let hist = &self.history[c].1;
        let mut yr = vec![0.0; n];
        let mut yi = vec![0.0; n];
        let mut peak = 0.0f64;
        for (p, (hr, hi)) in parts.iter().enumerate() {
            let Some((xr, xi, xmax)) = hist.get(p) else { break };
            peak = peak.max(*xmax);
            for j in 0..n {
                yr[j] += xr[j] * hr[j] - xi[j] * hi[j];
                yi[j] += xr[j] * hi[j] + xi[j] * hr[j];
            }
        }
        dsp::fft(&mut yr, &mut yi, true);
        // What is left below the FFT's rounding error is zero (a linear
        // convolution that sums to exactly 0 should give 0).
        let floor = 1e-13 * self.l1[k] * peak;
        for i in 0..QUANTUM {
            let y = yr[QUANTUM + i] / n as f64;
            if y.abs() > floor {
                out[i] += y as f32;
            }
        }
    }

    /// Take in one block of input channel `c`.
    fn push(&mut self, c: usize, block: &Block) {
        let n = 2 * QUANTUM;
        let keep = self.parts.iter().map(|p| p.len()).max().unwrap_or(0);
        while self.history.len() <= c {
            self.history.push((vec![0.0; QUANTUM], Default::default()));
        }
        let (prev, spectra) = &mut self.history[c];
        let mut re = vec![0.0; n];
        let mut im = vec![0.0; n];
        re[..QUANTUM].copy_from_slice(prev);
        let mut xmax = prev.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        for i in 0..QUANTUM {
            xmax = xmax.max((block[i] as f64).abs());
            re[QUANTUM + i] = block[i] as f64;
            prev[i] = block[i] as f64;
        }
        dsp::fft(&mut re, &mut im, false);
        spectra.push_front((re, im, xmax));
        spectra.truncate(keep);
    }
}

/// The spec's normalization of an impulse response (ConvolverNode,
/// `normalize`): scaled RMS power.
fn normalization_scale(d: &AudioData) -> f64 {
    let channels = d.channels.len();
    let length = d.len();
    let mut power = 0.0f64;
    for ch in &d.channels {
        power += ch.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>();
    }
    let mut power = (power / (channels * length).max(1) as f64).sqrt();
    if !power.is_finite() || power < 0.000125 {
        power = 0.000125;
    }
    let mut scale = 1.0 / power * 0.00125;
    if d.rate > 0.0 {
        scale *= 44100.0 / d.rate;
    }
    if channels == 4 {
        scale *= 0.5;
    }
    scale
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistanceModel {
    Linear,
    Inverse,
    Exponential,
}

/// PannerNode's attributes (its AudioParams are position X/Y/Z then
/// orientation X/Y/Z). Both panning models pan with equal power.
#[derive(Debug)]
pub struct Panner {
    pub hrtf: bool,
    pub distance_model: DistanceModel,
    pub ref_distance: f64,
    pub max_distance: f64,
    pub rolloff: f64,
    pub cone_inner: f64,
    pub cone_outer: f64,
    pub cone_outer_gain: f64,
}

/// An AudioWorkletNode's state in the rendering graph.
#[derive(Debug)]
pub struct Worklet {
    /// Explicit channel count per output, or `None` for dynamic (1-in/1-out matches input).
    pub out_channels: Vec<Option<usize>>,
    /// Real-time contexts queue input quanta for JS polling and pop output quanta back.
    pub ready: std::collections::VecDeque<WorkletRequest>,
    pub output: std::collections::VecDeque<Vec<Bus>>,
}

/// Snapshot of one quantum's inputs and parameters for a `Kind::Worklet` node.
#[derive(Debug)]
pub struct WorkletRequest {
    pub id: usize,
    pub frame: u64,
    /// Per input: channels of 128 frames, or empty if the input has no connections.
    pub inputs: Vec<Vec<Block>>,
    /// Per output: expected channel count for this quantum.
    pub out_channels: Vec<usize>,
    /// Per AudioParam: `(constant, buf)` — 1 value if constant/k-rate, 128 if varying a-rate.
    pub params: Vec<(bool, Vec<f32>)>,
}

#[derive(Debug)]
pub enum Kind {
    Destination,
    Gain,
    Oscillator(Osc),
    BufferSource(BufferSource),
    ConstantSource(Sched),
    Delay(Delay),
    Biquad(Biquad),
    Compressor(Compressor),
    Analyser(Analyser),
    Splitter(usize),
    Merger(usize),
    StereoPanner,
    WaveShaper(Shaper),
    Iir(Iir),
    Script(Script),
    Worklet(Worklet),
    /// A source that is silent (MediaElementAudioSourceNode for now), or
    /// the AudioListener's parameters.
    Silent,
    Convolver(Convolver),
    Panner(Panner),
}

#[derive(Debug)]
pub struct Node {
    pub kind: Kind,
    /// Per input: the (node, output) pairs connected to it.
    pub inputs: Vec<Vec<(usize, usize)>>,
    pub params: Vec<Param>,
    pub channel_count: usize,
    pub mode: CountMode,
    pub interp: Interp,
    pub outputs: Vec<Bus>,
    /// The script side no longer holds the node.
    pub released: bool,
    /// Whether this node was actively processing in the current render quantum.
    pub active: bool,
    mixed: Vec<Bus>,
}

impl Node {
    fn is_source(&self) -> bool {
        matches!(self.kind, Kind::Oscillator(_) | Kind::BufferSource(_) | Kind::ConstantSource(_))
    }

    fn sched(&self) -> Option<&Sched> {
        match &self.kind {
            Kind::Oscillator(o) => Some(&o.sched),
            Kind::BufferSource(b) => Some(&b.sched),
            Kind::ConstantSource(s) => Some(s),
            _ => None,
        }
    }

    pub fn sched_mut(&mut self) -> Option<&mut Sched> {
        match &mut self.kind {
            Kind::Oscillator(o) => Some(&mut o.sched),
            Kind::BufferSource(b) => Some(&mut b.sched),
            Kind::ConstantSource(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Step {
    Process(usize),
    DelayRead(usize),
    DelayWrite(usize),
}

/// Something the script side has to hear about.
#[derive(Debug, Clone, PartialEq)]
pub enum GraphEvent {
    /// A scheduled source node finished (its `ended` event).
    Ended(usize),
}

pub struct Graph {
    pub sample_rate: f64,
    /// The first frame of the next quantum (currentTime * sampleRate).
    pub frame: u64,
    pub nodes: Vec<Option<Box<Node>>>,
    order: Vec<Step>,
    order_dirty: bool,
    pub events: Vec<GraphEvent>,
    released: usize,
    listener: Option<usize>,
    /// Nodes in a cycle without a delay: they output silence.
    muted: Vec<bool>,
}

pub const DESTINATION: usize = 0;

/// Most positive single float, the default range of many parameters.
pub const FLT_MAX: f32 = f32::MAX;

impl Graph {
    pub fn new(sample_rate: f64, channels: usize) -> Graph {
        let mut g = Graph { sample_rate, frame: 0, nodes: Vec::new(), order: Vec::new(), order_dirty: true, events: Vec::new(), released: 0, listener: None, muted: Vec::new() };
        g.add(Kind::Destination, 1, 1, channels, CountMode::Explicit, Interp::Speakers, Vec::new());
        g
    }

    pub fn current_time(&self) -> f64 {
        self.frame as f64 / self.sample_rate
    }

    fn add(&mut self, kind: Kind, inputs: usize, outputs: usize, channel_count: usize, mode: CountMode, interp: Interp, params: Vec<Param>) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Some(Box::new(Node {
            kind,
            inputs: vec![Vec::new(); inputs],
            params,
            channel_count,
            mode,
            interp,
            outputs: vec![vec![SILENT]; outputs],
            released: false,
            active: false,
            mixed: vec![vec![SILENT]; inputs],
        })));
        self.order_dirty = true;
        id
    }

    pub fn node(&self, id: usize) -> Option<&Node> {
        self.nodes.get(id).and_then(|n| n.as_deref())
    }

    pub fn node_mut(&mut self, id: usize) -> Option<&mut Node> {
        self.nodes.get_mut(id).and_then(|n| n.as_deref_mut())
    }

    pub fn param_mut(&mut self, id: usize, index: usize) -> Option<&mut Param> {
        self.node_mut(id).and_then(|n| n.params.get_mut(index))
    }

    /// Make a node of the named type (the interface name without "Node").
    /// `n` is the number of outputs of a splitter / inputs of a merger.
    pub fn create(&mut self, kind: &str, n: usize) -> Option<usize> {
        let nyq = (self.sample_rate / 2.0) as f32;
        let p = Param::new;
        use CountMode::*;
        use Interp::*;
        Some(match kind {
            "Gain" => self.add(Kind::Gain, 1, 1, 2, Max, Speakers, vec![p(1.0, -FLT_MAX, FLT_MAX, true)]),
            "Oscillator" => self.add(
                Kind::Oscillator(Osc { sched: Sched::default(), wave: dsp::builtin_tables("sine"), sine: true, phase: 0.0, started: false }),
                0,
                1,
                2,
                Max,
                Speakers,
                vec![p(440.0, -nyq, nyq, true), p(0.0, -153600.0, 153600.0, true)],
            ),
            "AudioBufferSource" => self.add(
                Kind::BufferSource(BufferSource { duration: f64::INFINITY, ..Default::default() }),
                0,
                1,
                2,
                Max,
                Speakers,
                vec![p(1.0, -FLT_MAX, FLT_MAX, false), p(0.0, -FLT_MAX, FLT_MAX, false)],
            ),
            "ConstantSource" => self.add(Kind::ConstantSource(Sched::default()), 0, 1, 2, Max, Speakers, vec![p(1.0, -FLT_MAX, FLT_MAX, true)]),
            "Delay" => {
                // n is the maximum delay in frames.
                self.add(Kind::Delay(Delay { max_frames: n, ring: Vec::new(), ch_ring: Vec::new(), write: 0, in_cycle: false }), 1, 1, 2, Max, Speakers, vec![p(0.0, 0.0, n as f32 / self.sample_rate as f32, true)])
            }
            "BiquadFilter" => self.add(
                Kind::Biquad(Biquad { kind: BiquadType::Lowpass, state: Vec::new() }),
                1,
                1,
                2,
                Max,
                Speakers,
                vec![
                    p(350.0, 0.0, nyq, true),
                    p(0.0, -1200.0 * FLT_MAX.log2(), 1200.0 * FLT_MAX.log2(), true),
                    p(1.0, -FLT_MAX, FLT_MAX, true),
                    p(0.0, -FLT_MAX, 40.0 * FLT_MAX.log10(), true),
                ],
            ),
            "DynamicsCompressor" => {
                let makeup = dsp::linear_to_db(dsp::makeup_gain(-24.0, 30.0, 12.0)) as f32;
                let mut params = vec![
                    p(-24.0, -100.0, 0.0, false),
                    p(30.0, 0.0, 40.0, false),
                    p(12.0, 1.0, 20.0, false),
                    p(0.003, 0.0, 1.0, false),
                    p(0.25, 0.0, 1.0, false),
                    p(0.0, -FLT_MAX, 20.0 * FLT_MAX.log10(), false),
                ];
                params[5].current = makeup;
                self.add(
                    Kind::Compressor(Compressor { ring: Vec::new(), pos: 0, detector: 0.0, gain: 1.0, reduction: 0.0, auto_makeup: true }),
                    1,
                    1,
                    2,
                    ClampedMax,
                    Speakers,
                    params,
                )
            }
            "Analyser" => self.add(
                Kind::Analyser(Analyser {
                    fft_size: 2048,
                    min_db: -100.0,
                    max_db: -30.0,
                    smoothing: 0.8,
                    ring: vec![0.0; ANALYSER_RING],
                    pos: 0,
                    smoothed: Vec::new(),
                    last_fft: None,
                    db: Vec::new(),
                }),
                1,
                1,
                2,
                Max,
                Speakers,
                Vec::new(),
            ),
            "ChannelSplitter" => self.add(Kind::Splitter(n), 1, n, n, Explicit, Discrete, Vec::new()),
            "ChannelMerger" => self.add(Kind::Merger(n), n, 1, 1, Explicit, Speakers, Vec::new()),
            "StereoPanner" => self.add(Kind::StereoPanner, 1, 1, 2, ClampedMax, Speakers, vec![p(0.0, -1.0, 1.0, true)]),
            "WaveShaper" => self.add(Kind::WaveShaper(Shaper { curve: None }), 1, 1, 2, Max, Speakers, Vec::new()),
            // AudioListener: positionX/Y/Z, forwardX/Y/Z, upX/Y/Z (no panner uses them yet).
            "Listener" => self.listener(),
            "Convolver" => self.add(Kind::Convolver(Convolver::default()), 1, 1, 2, ClampedMax, Speakers, Vec::new()),
            "Panner" => {
                self.listener();
                let params = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0].iter().map(|v| p(*v, -FLT_MAX, FLT_MAX, true)).collect();
                self.add(
                    Kind::Panner(Panner {
                        hrtf: false,
                        distance_model: DistanceModel::Inverse,
                        ref_distance: 1.0,
                        max_distance: 10000.0,
                        rolloff: 1.0,
                        cone_inner: 360.0,
                        cone_outer: 360.0,
                        cone_outer_gain: 0.0,
                    }),
                    1,
                    1,
                    2,
                    ClampedMax,
                    Speakers,
                    params,
                )
            }
            "MediaElementAudioSource" | "MediaStreamAudioSource" => self.add(Kind::Silent, 0, 1, 2, Max, Speakers, Vec::new()),
            "MediaStreamAudioDestination" => self.add(Kind::Silent, 1, 0, 2, Explicit, Speakers, Vec::new()),
            _ => return None,
        })
    }

    /// The AudioListener's node (made when first needed): it has no
    /// connections, and its parameters are computed before anything else.
    pub fn listener(&mut self) -> usize {
        if let Some(l) = self.listener {
            return l;
        }
        let params = [0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 1.0, 0.0].iter().map(|v| Param::new(*v, -FLT_MAX, FLT_MAX, true)).collect();
        let id = self.add(Kind::Silent, 0, 0, 2, CountMode::Max, Interp::Speakers, params);
        self.listener = Some(id);
        id
    }

    pub fn create_iir(&mut self, b: Vec<f64>, a: Vec<f64>) -> usize {
        let a0 = a[0];
        let b = b.iter().map(|x| x / a0).collect();
        let a = a.iter().map(|x| x / a0).collect();
        self.add(Kind::Iir(Iir { b, a, state: Vec::new() }), 1, 1, 2, CountMode::Max, Interp::Speakers, Vec::new())
    }

    pub fn create_script(&mut self, buffer_size: usize, in_channels: usize, out_channels: usize) -> usize {
        // Double-buffered output queue gives the spec's 2 * buffer_size latency.
        let ch = out_channels.max(1);
        let mut output = std::collections::VecDeque::new();
        output.push_back(vec![vec![0.0; buffer_size]; ch]);
        output.push_back(vec![vec![0.0; buffer_size]; ch]);
        let s = Script { buffer_size, out_channels: ch, input: vec![Vec::new(); in_channels.max(1)], ready: Vec::new(), output, out_pos: 0 };
        self.add(Kind::Script(s), 1, 1, in_channels.max(1), CountMode::Explicit, Interp::Speakers, Vec::new())
    }

    pub fn create_worklet(&mut self, n_in: usize, n_out: usize, out_channels: Vec<Option<usize>>, params: Vec<Param>) -> usize {
        let w = Worklet { out_channels, ready: Default::default(), output: Default::default() };
        self.add(Kind::Worklet(w), n_in, n_out, 2, CountMode::Max, Interp::Speakers, params)
    }

    pub fn connect(&mut self, from: usize, output: usize, to: usize, input: usize) {
        if let Some(n) = self.node_mut(to) {
            if let Some(i) = n.inputs.get_mut(input) {
                if !i.contains(&(from, output)) {
                    i.push((from, output));
                }
            }
        }
        self.order_dirty = true;
    }

    pub fn connect_param(&mut self, from: usize, output: usize, to: usize, param: usize) {
        if let Some(p) = self.param_mut(to, param) {
            if !p.inputs.contains(&(from, output)) {
                p.inputs.push((from, output));
            }
        }
        self.order_dirty = true;
    }

    /// Whether `from` (output `output`, or any) feeds node `to` (input
    /// `input`, or any) or one of `to`'s parameters (`param`, or any).
    pub fn is_connected(&self, from: usize, output: Option<usize>, to: usize, input: Option<usize>, param: Option<usize>) -> bool {
        let Some(n) = self.node(to) else { return false };
        let hit = |c: &(usize, usize)| c.0 == from && output.is_none_or(|o| c.1 == o);
        match param {
            Some(p) => n.params.get(p).is_some_and(|p| p.inputs.iter().any(hit)),
            None => n.inputs.iter().enumerate().any(|(i, conns)| input.is_none_or(|x| x == i) && conns.iter().any(hit)),
        }
    }

    /// Remove connections from `from`: to node `to` (input `input`) or
    /// parameter `param` of `to`, or everything when `to` is `None`.
    /// Filters left as `None` match anything. Returns whether any went.
    pub fn disconnect(&mut self, from: usize, output: Option<usize>, to: Option<usize>, input: Option<usize>, param: Option<usize>) -> bool {
        let mut any = false;
        for (id, slot) in self.nodes.iter_mut().enumerate() {
            let Some(n) = slot else { continue };
            if to.is_some_and(|t| t != id) {
                continue;
            }
            let keep = |c: &(usize, usize)| !(c.0 == from && output.is_none_or(|o| c.1 == o));
            if param.is_none() || to.is_none() {
                if to.is_none() || param.is_none() {
                    for (i, conns) in n.inputs.iter_mut().enumerate() {
                        if input.is_some_and(|x| x != i) {
                            continue;
                        }
                        let before = conns.len();
                        conns.retain(keep);
                        any |= conns.len() != before;
                    }
                }
            }
            if to.is_none() || param.is_some() {
                for (i, p) in n.params.iter_mut().enumerate() {
                    if param.is_some_and(|x| x != i) {
                        continue;
                    }
                    let before = p.inputs.len();
                    p.inputs.retain(keep);
                    any |= p.inputs.len() != before;
                }
            }
        }
        self.order_dirty = true;
        any
    }

    /// The script side dropped its object for `id`: free it once it can no
    /// longer make sound or pass any on.
    pub fn release(&mut self, id: usize) {
        if id == DESTINATION {
            return;
        }
        if let Some(n) = self.node_mut(id) {
            n.released = true;
            self.released += 1;
        }
    }

    fn collect(&mut self) {
        if self.released == 0 {
            return;
        }
        let mut gone = Vec::new();
        for (id, slot) in self.nodes.iter().enumerate() {
            let Some(n) = slot else { continue };
            if !n.released {
                continue;
            }
            let dead = if n.is_source() {
                n.sched().is_some_and(|s| s.ended || s.start.is_none())
            } else {
                n.inputs.iter().all(|c| c.is_empty()) && n.params.iter().all(|p| p.inputs.is_empty()) && !matches!(n.kind, Kind::Script(_) | Kind::Worklet(_))
            };
            if dead {
                gone.push(id);
            }
        }
        for id in gone {
            self.nodes[id] = None;
            self.released -= 1;
            for n in self.nodes.iter_mut().flatten() {
                for conns in &mut n.inputs {
                    conns.retain(|c| c.0 != id);
                }
                for p in &mut n.params {
                    p.inputs.retain(|c| c.0 != id);
                }
            }
            self.order_dirty = true;
        }
    }

    pub fn live_nodes(&self) -> usize {
        self.nodes.iter().flatten().count()
    }

    fn sources_of(n: &Node) -> impl Iterator<Item = usize> + '_ {
        n.inputs.iter().flatten().chain(n.params.iter().flat_map(|p| p.inputs.iter())).map(|c| c.0)
    }

    fn compute_order(&mut self) {
        let count = self.nodes.len();
        for n in self.nodes.iter_mut().flatten() {
            if let Kind::Delay(d) = &mut n.kind {
                d.in_cycle = false;
            }
        }
        'again: loop {
            let mut order = Vec::new();
            let mut state = vec![0u8; count];
            let mut muted = vec![false; count];
            for (id, n) in self.nodes.iter().enumerate() {
                if let Some(Kind::Delay(d)) = n.as_ref().map(|n| &n.kind) {
                    if d.in_cycle {
                        order.push(Step::DelayRead(id));
                        state[id] = 2;
                    }
                }
            }
            if let Some(l) = self.listener {
                state[l] = 2;
            }
            for root in 0..count {
                if self.nodes[root].is_none() || state[root] != 0 {
                    continue;
                }
                // Depth-first, without recursion: (node, next source index).
                let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
                state[root] = 1;
                while let Some(&mut (id, ref mut next)) = stack.last_mut() {
                    let srcs: Vec<usize> = self.nodes[id].as_ref().map(|n| Self::sources_of(n).collect()).unwrap_or_default();
                    if *next < srcs.len() {
                        let s = srcs[*next];
                        *next += 1;
                        if s >= count || self.nodes[s].is_none() {
                            continue;
                        }
                        match state[s] {
                            0 => {
                                state[s] = 1;
                                stack.push((s, 0));
                            }
                            1 => {
                                // A cycle: the nodes on the stack from s on.
                                let at = stack.iter().position(|e| e.0 == s).unwrap_or(0);
                                let delay = stack[at..].iter().map(|e| e.0).find(|&n| matches!(self.nodes[n].as_ref().map(|n| &n.kind), Some(Kind::Delay(_))));
                                match delay {
                                    Some(d) => {
                                        if let Some(Kind::Delay(dl)) = self.nodes[d].as_mut().map(|n| &mut n.kind) {
                                            dl.in_cycle = true;
                                        }
                                        continue 'again;
                                    }
                                    None => {
                                        for e in &stack[at..] {
                                            muted[e.0] = true;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    } else {
                        state[id] = 2;
                        order.push(Step::Process(id));
                        stack.pop();
                    }
                }
            }
            for (id, n) in self.nodes.iter().enumerate() {
                if let Some(Kind::Delay(d)) = n.as_ref().map(|n| &n.kind) {
                    if d.in_cycle {
                        order.push(Step::DelayWrite(id));
                    }
                }
            }
            self.muted = muted;
            self.order = order;
            break;
        }
        self.order_dirty = false;
    }

    /// Begin a render quantum, returning the topological execution steps.
    pub fn begin_quantum(&mut self) -> Vec<Step> {
        if self.order_dirty {
            self.compute_order();
        }
        if let Some(l) = self.listener {
            self.process(l, Phase::Both, false);
        }
        self.order.clone()
    }

    /// Execute one step of a render quantum. When `sync_worklet` is true and
    /// the step is a `Kind::Worklet`, returns a [`WorkletRequest`] so the
    /// caller can invoke JS without holding the graph lock, then call
    /// [`Graph::finish_worklet`].
    pub fn run_step(&mut self, step: Step, sync_worklet: bool) -> Option<WorkletRequest> {
        match step {
            Step::Process(id) => self.process(id, Phase::Both, sync_worklet),
            Step::DelayRead(id) => self.process(id, Phase::Read, sync_worklet),
            Step::DelayWrite(id) => self.process(id, Phase::Write, sync_worklet),
        }
    }

    /// Apply the outputs produced by JS for a synchronous `Kind::Worklet` step.
    pub fn finish_worklet(&mut self, id: usize, outputs: Vec<Bus>) {
        let muted = self.muted.get(id).copied().unwrap_or(false);
        if let Some(node) = self.node_mut(id) {
            if muted {
                for o in &mut node.outputs {
                    set_channels(o, 1);
                }
                node.active = false;
            } else {
                for (o, bus) in node.outputs.iter_mut().zip(outputs) {
                    if bus.is_empty() {
                        set_channels(o, 1);
                    } else {
                        *o = bus;
                    }
                }
                if outputs_nonzero(&node.outputs) {
                    node.active = true;
                }
            }
        }
    }

    /// Advance the frame clock, collect released nodes, and return the
    /// destination's rendered bus.
    pub fn end_quantum(&mut self) -> &Bus {
        self.frame += QUANTUM as u64;
        self.collect();
        &self.nodes[DESTINATION].as_ref().expect("destination").mixed[0]
    }

    /// Render one quantum; returns the destination's channels.
    pub fn render_quantum(&mut self) -> &Bus {
        if self.order_dirty {
            self.compute_order();
        }
        let order = std::mem::take(&mut self.order);
        if let Some(l) = self.listener {
            self.process(l, Phase::Both, false);
        }
        for step in &order {
            match *step {
                Step::Process(id) => {
                    self.process(id, Phase::Both, false);
                }
                Step::DelayRead(id) => {
                    self.process(id, Phase::Read, false);
                }
                Step::DelayWrite(id) => {
                    self.process(id, Phase::Write, false);
                }
            }
        }
        if self.order.is_empty() {
            self.order = order;
        }
        self.frame += QUANTUM as u64;
        self.collect();
        &self.nodes[DESTINATION].as_ref().expect("destination").mixed[0]
    }

    fn process(&mut self, id: usize, phase: Phase, sync_worklet: bool) -> Option<WorkletRequest> {
        let Some(mut node) = self.nodes[id].take() else { return None };
        let sr = self.sample_rate;
        let frame = self.frame;
        // Inputs (not for the read half of a split delay, which uses what
        // it was given before).
        if phase != Phase::Read {
            for i in 0..node.inputs.len() {
                let mut bus = std::mem::take(&mut node.mixed[i]);
                let count = match node.kind {
                    Kind::Merger(_) => 1,
                    _ => node.channel_count,
                };
                mix_input(&self.nodes, &node.inputs[i], node.mode, count, node.interp, &mut bus);
                node.mixed[i] = bus;
            }
        }
        if phase != Phase::Write {
            for p in node.params.iter_mut() {
                if p.inputs.is_empty() {
                    p.compute(frame, sr, None);
                } else {
                    let mut bus = Vec::new();
                    mix_input(&self.nodes, &p.inputs, CountMode::Explicit, 1, Interp::Speakers, &mut bus);
                    p.compute(frame, sr, Some(&bus[0]));
                }
            }
        }
        let any_in_active = node
            .inputs
            .iter()
            .any(|conns| conns.iter().any(|&(src, _)| self.nodes.get(src).and_then(|n| n.as_ref()).is_some_and(|n| n.active)));
        let was_ended = node.sched().is_some_and(|s| s.ended);
        let end_of_quantum = (frame + QUANTUM as u64) as f64 / sr;
        let mut events = Vec::new();
        let mut worklet_req = None;
        if let Kind::Panner(p) = &node.kind {
            let listener: Vec<Block> = match self.listener.and_then(|l| self.nodes[l].as_ref()) {
                Some(l) => l.params.iter().map(|p| p.buf.as_slice().try_into().unwrap_or(SILENT)).collect(),
                None => Vec::new(),
            };
            process_panner(p, &node.params, &listener, &node.mixed[0], &mut node.outputs[0]);
        } else if let Kind::Worklet(w) = &mut node.kind {
            let inputs: Vec<Vec<Block>> = node
                .inputs
                .iter()
                .enumerate()
                .map(|(i, conns)| {
                    let active = conns.iter().any(|&(src, _)| self.nodes.get(src).and_then(|n| n.as_ref()).is_some_and(|n| n.active));
                    if active { node.mixed[i].clone() } else { Vec::new() }
                })
                .collect();
            let out_channels: Vec<usize> = w
                .out_channels
                .iter()
                .map(|c| match c {
                    Some(n) => *n,
                    None => {
                        if node.inputs.len() == 1 && node.outputs.len() == 1 {
                            inputs.first().map_or(1, |b| b.len().max(1))
                        } else {
                            1
                        }
                    }
                })
                .collect();
            let params: Vec<(bool, Vec<f32>)> = node
                .params
                .iter()
                .map(|p| {
                    if p.constant || !p.a_rate {
                        (true, vec![p.buf[0]])
                    } else {
                        (false, p.buf.clone())
                    }
                })
                .collect();
            for (o, &ch) in node.outputs.iter_mut().zip(&out_channels) {
                set_channels(o, ch);
            }
            let req = WorkletRequest { id, frame, inputs, out_channels, params };
            if sync_worklet {
                worklet_req = Some(req);
            } else {
                w.ready.push_back(req);
                while w.ready.len() > 8 {
                    w.ready.pop_front();
                }
                if let Some(buses) = w.output.pop_front() {
                    for (o, bus) in node.outputs.iter_mut().zip(buses) {
                        if !bus.is_empty() {
                            *o = bus;
                        }
                    }
                }
            }
        } else {
            node_process(&mut node, id, frame, sr, phase, &mut events);
        }
        if worklet_req.is_none() && self.muted.get(id).copied().unwrap_or(false) {
            for o in &mut node.outputs {
                set_channels(o, 1);
            }
        }
        node.active = match &node.kind {
            Kind::Oscillator(o) => !was_ended && o.sched.start.is_some_and(|s| s < end_of_quantum),
            Kind::ConstantSource(s) => !was_ended && s.start.is_some_and(|st| st < end_of_quantum),
            Kind::BufferSource(b) => !was_ended && b.buffer.is_some() && b.sched.start.is_some_and(|s| s < end_of_quantum),
            Kind::Script(_) => true,
            Kind::Destination | Kind::Silent => false,
            _ => any_in_active || outputs_nonzero(&node.outputs),
        };
        self.events.extend(events);
        self.nodes[id] = Some(node);
        worklet_req
    }

    // ----- Script-facing state -------------------------------------------------

    pub fn set_oscillator_wave(&mut self, id: usize, wave: Arc<WaveTables>, sine: bool) {
        if let Some(Kind::Oscillator(o)) = self.node_mut(id).map(|n| &mut n.kind) {
            o.wave = wave;
            o.sine = sine;
        }
    }

    /// Render `frames` (a multiple of the quantum) into `out`, one Vec per
    /// channel, appending.
    pub fn render_into(&mut self, frames: usize, out: &mut [Vec<f32>]) {
        let mut done = 0;
        while done < frames {
            let bus = self.render_quantum();
            let n = (frames - done).min(QUANTUM);
            for (c, ch) in out.iter_mut().enumerate() {
                let src = bus.get(c).unwrap_or(&SILENT);
                ch.extend_from_slice(&src[..n]);
            }
            done += QUANTUM;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Both,
    Read,
    Write,
}

/// Sum the connections into one input, each up- or down-mixed to the
/// input's computed channel count (spec "Channel Up-Mixing and
/// Down-Mixing").
fn mix_input(nodes: &[Option<Box<Node>>], conns: &[(usize, usize)], mode: CountMode, count: usize, interp: Interp, out: &mut Bus) {
    let sources: Vec<&Bus> = conns.iter().filter_map(|&(n, o)| nodes.get(n).and_then(|n| n.as_ref()).and_then(|n| n.outputs.get(o))).collect();
    let max = sources.iter().map(|b| b.len()).max().unwrap_or(0);
    let computed = if sources.is_empty() {
        if mode == CountMode::Explicit { count } else { 1 }
    } else {
        match mode {
            CountMode::Max => max,
            CountMode::ClampedMax => max.min(count),
            CountMode::Explicit => count,
        }
    }
    .max(1);
    out.clear();
    out.resize(computed, SILENT);
    for src in sources {
        mix_add(src, out, interp);
    }
}

/// Add `src` into `dst`, converting its channel layout.
pub fn mix_add(src: &Bus, dst: &mut Bus, interp: Interp) {
    let (s, d) = (src.len(), dst.len());
    let add = |dst: &mut Block, src: &Block, g: f32| {
        for (a, b) in dst.iter_mut().zip(src) {
            *a += *b * g;
        }
    };
    if s == d || interp == Interp::Discrete || !matches!((s, d), (1 | 2 | 4 | 6, 1 | 2 | 4 | 6)) {
        for c in 0..s.min(d) {
            add(&mut dst[c], &src[c], 1.0);
        }
        return;
    }
    let h = std::f32::consts::FRAC_1_SQRT_2;
    match (s, d) {
        (1, 2) | (1, 4) => {
            add(&mut dst[0], &src[0], 1.0);
            add(&mut dst[1], &src[0], 1.0);
        }
        (1, 6) => add(&mut dst[2], &src[0], 1.0),
        (2, 4) | (2, 6) => {
            add(&mut dst[0], &src[0], 1.0);
            add(&mut dst[1], &src[1], 1.0);
        }
        (4, 6) => {
            add(&mut dst[0], &src[0], 1.0);
            add(&mut dst[1], &src[1], 1.0);
            add(&mut dst[4], &src[2], 1.0);
            add(&mut dst[5], &src[3], 1.0);
        }
        (2, 1) => {
            add(&mut dst[0], &src[0], 0.5);
            add(&mut dst[0], &src[1], 0.5);
        }
        (4, 1) => {
            for c in 0..4 {
                add(&mut dst[0], &src[c], 0.25);
            }
        }
        (6, 1) => {
            add(&mut dst[0], &src[0], h);
            add(&mut dst[0], &src[1], h);
            add(&mut dst[0], &src[2], 1.0);
            add(&mut dst[0], &src[4], 0.5);
            add(&mut dst[0], &src[5], 0.5);
        }
        (4, 2) => {
            add(&mut dst[0], &src[0], 0.5);
            add(&mut dst[0], &src[2], 0.5);
            add(&mut dst[1], &src[1], 0.5);
            add(&mut dst[1], &src[3], 0.5);
        }
        (6, 2) => {
            add(&mut dst[0], &src[0], 1.0);
            add(&mut dst[0], &src[2], h);
            add(&mut dst[0], &src[4], h);
            add(&mut dst[1], &src[1], 1.0);
            add(&mut dst[1], &src[2], h);
            add(&mut dst[1], &src[5], h);
        }
        (6, 4) => {
            add(&mut dst[0], &src[0], 1.0);
            add(&mut dst[0], &src[2], h);
            add(&mut dst[1], &src[1], 1.0);
            add(&mut dst[1], &src[2], h);
            add(&mut dst[2], &src[4], 1.0);
            add(&mut dst[3], &src[5], 1.0);
        }
        _ => {
            for c in 0..s.min(d) {
                add(&mut dst[c], &src[c], 1.0);
            }
        }
    }
}

fn set_channels(bus: &mut Bus, n: usize) {
    bus.clear();
    bus.resize(n.max(1), SILENT);
}

fn outputs_nonzero(outputs: &[Bus]) -> bool {
    outputs.iter().any(|bus| bus.iter().any(|blk| blk.iter().any(|&x| x != 0.0)))
}

/// Mark the end of a scheduled source: its output becomes one silent channel.
fn end_source(sched: &mut Sched, id: usize, events: &mut Vec<GraphEvent>) {
    if !sched.ended {
        sched.ended = true;
        events.push(GraphEvent::Ended(id));
    }
}

fn node_process(node: &mut Node, id: usize, frame: u64, sr: f64, phase: Phase, events: &mut Vec<GraphEvent>) {
    let t0 = frame as f64 / sr;
    let Node { kind, params, outputs, mixed, .. } = node;
    match kind {
        Kind::Panner(_) | Kind::Worklet(_) => {}
        Kind::Convolver(cv) => {
            let input = &mixed[0];
            let out = &mut outputs[0];
            let irs = cv.parts.len();
            if irs == 0 {
                set_channels(out, 1);
                return;
            }
            // Mono only for a mono input and a mono response.
            let stereo_in = input.len() >= 2;
            for (c, b) in input.iter().enumerate().take(2) {
                cv.push(c, b);
            }
            if !stereo_in && irs >= 2 {
                // A mono input feeds both sides.
                cv.push(1, &input[0]);
            }
            let out_ch = if !stereo_in && irs == 1 { 1 } else { 2 };
            set_channels(out, out_ch);
            match (out_ch, irs) {
                (1, _) => cv.convolve(0, 0, &mut out[0]),
                (_, 1) => {
                    cv.convolve(0, 0, &mut out[0]);
                    if stereo_in {
                        cv.convolve(1, 0, &mut out[1]);
                    } else {
                        let first = out[0];
                        out[1] = first;
                    }
                }
                (_, 4) => {
                    // True stereo: LL, LR, RL, RR.
                    cv.convolve(0, 0, &mut out[0]);
                    cv.convolve(1, 2, &mut out[0]);
                    cv.convolve(0, 1, &mut out[1]);
                    cv.convolve(1, 3, &mut out[1]);
                }
                _ => {
                    cv.convolve(0, 0, &mut out[0]);
                    cv.convolve(1, 1, &mut out[1]);
                }
            }
        }
        Kind::Destination | Kind::Silent => {
            if let Some(o) = outputs.first_mut() {
                set_channels(o, 1);
            }
        }
        Kind::Gain => {
            let input = &mixed[0];
            let out = &mut outputs[0];
            set_channels(out, input.len());
            let g = &params[0].buf;
            for (o, i) in out.iter_mut().zip(input) {
                for k in 0..QUANTUM {
                    o[k] = i[k] * g[k];
                }
            }
        }
        Kind::ConstantSource(sched) => {
            let out = &mut outputs[0];
            set_channels(out, 1);
            if sched.ended {
                return;
            }
            let o = &mut out[0];
            for (k, x) in o.iter_mut().enumerate() {
                let t = (frame + k as u64) as f64 / sr;
                if sched.playing_at(t) {
                    *x = params[0].buf[k];
                }
            }
            if sched.stop.is_some_and(|s| (frame + QUANTUM as u64) as f64 / sr >= s) && sched.start.is_some() {
                end_source(sched, id, events);
            }
        }
        Kind::Oscillator(osc) => {
            let out = &mut outputs[0];
            set_channels(out, 1);
            if osc.sched.ended {
                return;
            }
            let nyq = sr / 2.0;
            let o = &mut out[0];
            for (k, x) in o.iter_mut().enumerate() {
                let t = (frame + k as u64) as f64 / sr;
                if !osc.sched.playing_at(t) {
                    continue;
                }
                let f = params[0].buf[k] as f64 * (params[1].buf[k] as f64 / 1200.0).exp2();
                let f = if f.is_finite() { f.clamp(-nyq, nyq) } else { 0.0 };
                if !osc.started {
                    let sub = (t - osc.sched.start.unwrap_or(t)).max(0.0);
                    osc.phase += sub * f;
                    osc.phase -= osc.phase.floor();
                    osc.started = true;
                }
                *x = if osc.sine {
                    if f.abs() >= nyq { 0.0 } else { (osc.phase * std::f64::consts::TAU).sin() as f32 }
                } else {
                    match osc.wave.table_for(f, sr) {
                        Some(table) => {
                            let pos = osc.phase * dsp::TABLE_SIZE as f64;
                            let i = pos.floor() as usize % dsp::TABLE_SIZE;
                            let j = (i + 1) % dsp::TABLE_SIZE;
                            let fr = (pos - pos.floor()) as f32;
                            table[i] + (table[j] - table[i]) * fr
                        }
                        None => 0.0,
                    }
                };
                osc.phase += f / sr;
                osc.phase -= osc.phase.floor();
            }
            if osc.sched.stop.is_some_and(|s| (frame + QUANTUM as u64) as f64 / sr >= s) && osc.sched.start.is_some() {
                end_source(&mut osc.sched, id, events);
            }
        }
        Kind::BufferSource(b) => process_buffer_source(b, params, &mut outputs[0], id, frame, sr, events),
        Kind::Delay(d) => {
            let input = &mixed[0];
            let ch = input.len().max(d.ring.len()).max(1);
            let len = d.max_frames + 2 * QUANTUM + 2;
            if d.ring.len() < ch {
                d.ring.resize(ch, vec![0.0; len]);
            }
            if d.ch_ring.len() < len {
                d.ch_ring.resize(len, 0);
            }
            let min_delay = if d.in_cycle { QUANTUM as f64 } else { 0.0 };
            if phase != Phase::Write {
                if phase == Phase::Both {
                    for k in 0..QUANTUM {
                        let w = (d.write + k) % len;
                        for (c, r) in d.ring.iter_mut().enumerate() {
                            r[w] = input.get(c).map_or(0.0, |b| b[k]);
                        }
                        d.ch_ring[w] = input.len().min(u8::MAX as usize) as u8;
                    }
                }
                let mut out_ch = 1usize;
                for k in 0..QUANTUM {
                    let delay = (params[0].buf[k] as f64 * sr).clamp(min_delay, d.max_frames as f64);
                    let pos = ((d.write + k) as f64 - delay).rem_euclid(len as f64);
                    let i = pos.floor() as usize % len;
                    let j = (i + 1) % len;
                    let f = pos - pos.floor();
                    let c_at = if f == 0.0 { d.ch_ring[i] } else { d.ch_ring[i].max(d.ch_ring[j]) } as usize;
                    out_ch = out_ch.max(c_at);
                }
                out_ch = out_ch.clamp(1, d.ring.len());
                let out = &mut outputs[0];
                set_channels(out, out_ch);
                for k in 0..QUANTUM {
                    let delay = (params[0].buf[k] as f64 * sr).clamp(min_delay, d.max_frames as f64);
                    let pos = ((d.write + k) as f64 - delay).rem_euclid(len as f64);
                    let i = pos.floor() as usize % len;
                    let j = (i + 1) % len;
                    let f = (pos - pos.floor()) as f32;
                    for (c, o) in out.iter_mut().enumerate() {
                        let r = &d.ring[c];
                        o[k] = r[i] + (r[j] - r[i]) * f;
                    }
                }
            }
            if phase == Phase::Write {
                for k in 0..QUANTUM {
                    let w = (d.write + k) % len;
                    for (c, r) in d.ring.iter_mut().enumerate() {
                        r[w] = input.get(c).map_or(0.0, |b| b[k]);
                    }
                    d.ch_ring[w] = input.len().min(u8::MAX as usize) as u8;
                }
            }
            if phase != Phase::Read {
                d.write = (d.write + QUANTUM) % len;
            }
        }
        Kind::Biquad(bq) => {
            let input = &mixed[0];
            let out = &mut outputs[0];
            set_channels(out, input.len());
            bq.state.resize(input.len(), [0.0; 4]);
            let constant = params.iter().all(|p| p.constant);
            let coef_at = |k: usize| -> Coefs {
                let f = params[0].buf[k] as f64 * (params[1].buf[k] as f64 / 1200.0).exp2();
                dsp::biquad_coefs(bq.kind, f.clamp(0.0, sr / 2.0), params[2].buf[k] as f64, params[3].buf[k] as f64, sr)
            };
            let fixed = coef_at(0);
            for (c, (o, i)) in out.iter_mut().zip(input).enumerate() {
                let s = &mut bq.state[c];
                for k in 0..QUANTUM {
                    let cf = if constant { fixed } else { coef_at(k) };
                    let x = i[k] as f64;
                    let y = cf[0] * x + cf[1] * s[0] + cf[2] * s[1] - cf[3] * s[2] - cf[4] * s[3];
                    s[1] = s[0];
                    s[0] = x;
                    s[3] = s[2];
                    s[2] = if y.abs() < 1e-300 { 0.0 } else { y };
                    o[k] = y as f32;
                }
            }
        }
        Kind::Compressor(c) => {
            let input = &mixed[0];
            let ch = input.len();
            let out = &mut outputs[0];
            set_channels(out, ch);
            let lookahead = (0.006 * sr).round() as usize;
            let len = lookahead + 1;
            if c.ring.len() != ch {
                c.ring.resize(ch, vec![0.0; len]);
            }
            let threshold = params[0].buf[0] as f64;
            let knee = params[1].buf[0] as f64;
            let ratio = params[2].buf[0] as f64;
            let attack = (params[3].buf[0] as f64 * sr).max(1.0);
            let release = (params[4].buf[0] as f64 * sr).max(1.0);
            let makeup = if c.auto_makeup { dsp::makeup_gain(threshold, knee, ratio) } else { dsp::db_to_linear(params[5].buf[0] as f64) };
            let attack_rate = 1.0 - (-1.0 / attack).exp();
            let release_rate = 1.0 - (-1.0 / release).exp();
            let mut metering = 0.0;
            for k in 0..QUANTUM {
                let x = input.iter().fold(0.0f64, |m, b| m.max((b[k] as f64).abs()));
                let attenuation = if x < 0.0001 { 1.0 } else { dsp::compress_linear(x, threshold, knee, ratio) / x };
                let releasing = attenuation > c.gain;
                // Detector curve: faster the closer to no reduction.
                let detector_rate = 0.2 + 0.8 * attenuation.clamp(0.0, 1.0);
                c.detector += (attenuation - c.detector) * detector_rate;
                c.detector = c.detector.min(1.0);
                let r = if c.detector > 0.0 { c.gain / c.detector } else { 1.0 };
                if releasing {
                    // Release: > 1, faster the deeper the reduction.
                    let rate = 1.0 + release_rate / r.max(1e-3);
                    c.gain = (c.gain * rate).min(1.0);
                } else {
                    let rate = attack_rate * (0.5 + 0.5 * r.min(1.0));
                    c.gain += (c.detector - c.gain) * rate;
                }
                let reduction = c.gain * makeup;
                metering = dsp::linear_to_db(c.gain);
                for (ci, o) in out.iter_mut().enumerate() {
                    let ring = &mut c.ring[ci];
                    let delayed = ring[c.pos];
                    ring[c.pos] = input[ci][k];
                    o[k] = (delayed as f64 * reduction) as f32;
                }
                c.pos = (c.pos + 1) % len;
            }
            c.reduction = metering as f32;
            if c.auto_makeup {
                params[5].current = dsp::linear_to_db(makeup) as f32;
            }
        }
        Kind::Analyser(a) => {
            let input = &mixed[0];
            let out = &mut outputs[0];
            out.clear();
            out.extend_from_slice(input);
            let mut mono = vec![SILENT];
            mix_add(input, &mut mono, Interp::Speakers);
            for k in 0..QUANTUM {
                a.ring[a.pos] = mono[0][k];
                a.pos = (a.pos + 1) % ANALYSER_RING;
            }
        }
        Kind::Splitter(n) => {
            let input = &mixed[0];
            for (c, o) in outputs.iter_mut().enumerate().take(*n) {
                set_channels(o, 1);
                if let Some(b) = input.get(c) {
                    o[0] = *b;
                }
            }
        }
        Kind::Merger(n) => {
            let out = &mut outputs[0];
            set_channels(out, *n);
            for (c, i) in mixed.iter().enumerate().take(*n) {
                out[c] = i[0];
            }
        }
        Kind::StereoPanner => {
            let input = &mixed[0];
            let out = &mut outputs[0];
            set_channels(out, 2);
            let half_pi = std::f64::consts::FRAC_PI_2;
            for k in 0..QUANTUM {
                let pan = (params[0].buf[k] as f64).clamp(-1.0, 1.0);
                if input.len() == 1 {
                    let x = (pan + 1.0) / 2.0;
                    let v = input[0][k] as f64;
                    out[0][k] = (v * (x * half_pi).cos()) as f32;
                    out[1][k] = (v * (x * half_pi).sin()) as f32;
                } else {
                    let (l, r) = (input[0][k] as f64, input[1][k] as f64);
                    if pan <= 0.0 {
                        let x = pan + 1.0;
                        out[0][k] = (l + r * (x * half_pi).cos()) as f32;
                        out[1][k] = (r * (x * half_pi).sin()) as f32;
                    } else {
                        let x = pan;
                        out[0][k] = (l * (x * half_pi).cos()) as f32;
                        out[1][k] = (r + l * (x * half_pi).sin()) as f32;
                    }
                }
            }
        }
        Kind::WaveShaper(s) => {
            let input = &mixed[0];
            let out = &mut outputs[0];
            out.clear();
            out.extend_from_slice(input);
            if let Some(curve) = s.curve.as_ref().filter(|c| !c.is_empty()) {
                let n = curve.len();
                for o in out.iter_mut() {
                    for x in o.iter_mut() {
                        let v = (n - 1) as f64 / 2.0 * (*x as f64 + 1.0);
                        *x = if v <= 0.0 || v.is_nan() {
                            curve[0]
                        } else if v >= (n - 1) as f64 {
                            curve[n - 1]
                        } else {
                            let k = v.floor() as usize;
                            let f = (v - k as f64) as f32;
                            (1.0 - f) * curve[k] + f * curve[k + 1]
                        };
                    }
                }
            }
        }
        Kind::Iir(f) => {
            let input = &mixed[0];
            let out = &mut outputs[0];
            set_channels(out, input.len());
            let hist = f.b.len().max(f.a.len());
            f.state.resize(input.len(), (vec![0.0; hist], vec![0.0; hist], 0));
            for (c, (o, i)) in out.iter_mut().zip(input).enumerate() {
                let (xs, ys, pos) = &mut f.state[c];
                for k in 0..QUANTUM {
                    let p = *pos;
                    xs[p] = i[k] as f64;
                    let mut y = 0.0;
                    for (j, b) in f.b.iter().enumerate() {
                        y += b * xs[(p + hist - j) % hist];
                    }
                    for (j, a) in f.a.iter().enumerate().skip(1) {
                        y -= a * ys[(p + hist - j) % hist];
                    }
                    if y.abs() < 1e-300 {
                        y = 0.0;
                    }
                    ys[p] = y;
                    o[k] = y as f32;
                    *pos = (p + 1) % hist;
                }
            }
        }
        Kind::Script(s) => {
            let input = &mixed[0];
            for (c, gathered) in s.input.iter_mut().enumerate() {
                gathered.extend_from_slice(input.get(c).unwrap_or(&SILENT));
            }
            if s.input[0].len() >= s.buffer_size {
                let block: Vec<Vec<f32>> = s.input.iter_mut().map(std::mem::take).collect();
                // The block the script makes now is played one buffer later.
                s.ready.push((t0 + QUANTUM as f64 / sr, block));
            }
            let out = &mut outputs[0];
            set_channels(out, s.out_channels);
            for k in 0..QUANTUM {
                if let Some(front) = s.output.front() {
                    for (c, o) in out.iter_mut().enumerate() {
                        o[k] = front.get(c).and_then(|ch| ch.get(s.out_pos)).copied().unwrap_or(0.0);
                    }
                    s.out_pos += 1;
                    if s.out_pos >= s.buffer_size {
                        s.output.pop_front();
                        s.out_pos = 0;
                    }
                }
            }
        }
    }
}

fn process_buffer_source(b: &mut BufferSource, params: &[Param], out: &mut Bus, id: usize, frame: u64, sr: f64, events: &mut Vec<GraphEvent>) {
    if b.sched.ended {
        set_channels(out, 1);
        return;
    }
    let Some(start) = b.sched.start else {
        set_channels(out, 1);
        return;
    };
    let end_of_quantum = (frame + QUANTUM as u64) as f64 / sr;
    let Some(buf) = b.buffer.clone() else {
        set_channels(out, 1);
        end_source(&mut b.sched, id, events);
        return;
    };
    if start >= end_of_quantum {
        set_channels(out, 1);
        return;
    }
    let channels = buf.channels.len().max(1);
    set_channels(out, channels);
    let rate = params[0].buf[0] as f64 * (params[1].buf[0] as f64 / 1200.0).exp2();
    let rate = if rate.is_finite() { rate } else { 0.0 };
    let len = buf.len();
    let br = buf.rate;
    let duration = len as f64 / br;
    // Loop points in buffer frames, safely clamped to [0, len].
    let (ls, le) = if b.looping {
        if b.loop_end > 0.0 {
            let s = b.loop_start.max(0.0) * br;
            let e = b.loop_end.min(duration) * br;
            if s < e { (s, e) } else { (0.0, len as f64) }
        } else {
            (0.0, len as f64)
        }
    } else {
        b.entered_loop = false;
        (0.0, len as f64)
    };
    let step = rate * br / sr;
    let duration_frames = b.duration * br;
    let stop = b.sched.stop.unwrap_or(f64::INFINITY);
    let mut finished = false;
    for k in 0..QUANTUM {
        let t = (frame + k as u64) as f64 / sr;
        if t < start {
            continue;
        }
        if t >= stop || b.elapsed >= duration_frames {
            finished = true;
            break;
        }
        if !b.started {
            let mut offset = b.offset * br;
            if !b.looping {
                offset = offset.min(len as f64);
            }
            if b.looping && rate >= 0.0 && offset >= le {
                offset = le;
            }
            if rate < 0.0 && b.looping && offset < ls {
                offset = ls;
            }
            let sub = ((t - start) * sr).clamp(0.0, 1.0);
            let frac_step = sub * step;
            b.pos = offset + frac_step;
            b.elapsed = frac_step.abs();
            b.started = true;
            if b.elapsed >= duration_frames {
                finished = true;
                break;
            }
        }
        if b.looping {
            let offset = b.offset * br;
            if !b.entered_loop {
                if offset < le && b.pos >= ls {
                    b.entered_loop = true;
                }
                if offset >= le && b.pos < le {
                    b.entered_loop = true;
                }
            }
            if b.entered_loop && le > ls {
                while b.pos >= le {
                    b.pos -= le - ls;
                }
                while b.pos < ls {
                    b.pos += le - ls;
                }
            }
        } else if (step >= 0.0 && b.pos >= len as f64) || (step < 0.0 && b.pos < 0.0) {
            finished = true;
            break;
        }
        if b.pos >= 0.0 && b.pos < len as f64 {
            let i = b.pos.floor() as usize;
            let f = (b.pos - i as f64) as f32;
            for (c, o) in out.iter_mut().enumerate() {
                let data = &buf.channels[c];
                let a = data[i];
                o[k] = if f == 0.0 {
                    a
                } else {
                    let next = if i + 1 < len && !(b.looping && b.entered_loop && (i + 1) as f64 >= le) {
                        data[i + 1]
                    } else if b.looping && b.entered_loop {
                        let j = (ls + ((i + 1) as f64 - le)).max(0.0) as usize;
                        data.get(j).copied().unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    a + (next - a) * f
                };
            }
        }
        b.pos += step;
        b.elapsed += step.abs();
    }
    if finished || end_of_quantum > stop {
        end_source(&mut b.sched, id, events);
    }
}

// ----- Analyser read-out -------------------------------------------------------------------

impl Analyser {
    /// The most recent `fft_size` frames.
    pub fn time_data(&self) -> Vec<f32> {
        let n = self.fft_size;
        (0..n).map(|i| self.ring[(self.pos + ANALYSER_RING - n + i) % ANALYSER_RING]).collect()
    }

    /// The current frequency data in dB, smoothing once per quantum.
    pub fn frequency_db(&mut self, frame: u64) -> &[f32] {
        let n = self.fft_size;
        if self.last_fft == Some((frame, n)) && self.db.len() == n / 2 {
            return &self.db;
        }
        let x = self.time_data();
        let mut re: Vec<f64> = x
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let w = 0.42 - 0.5 * (std::f64::consts::TAU * i as f64 / n as f64).cos() + 0.08 * (2.0 * std::f64::consts::TAU * i as f64 / n as f64).cos();
                *v as f64 * w
            })
            .collect();
        let mut im = vec![0.0; n];
        dsp::fft(&mut re, &mut im, false);
        if self.smoothed.len() != n / 2 {
            self.smoothed = vec![0.0; n / 2];
        }
        let tau = self.smoothing;
        self.db.clear();
        for k in 0..n / 2 {
            let mag = (re[k] * re[k] + im[k] * im[k]).sqrt() / n as f64;
            let mut s = tau * self.smoothed[k] + (1.0 - tau) * mag;
            if !s.is_finite() {
                s = 0.0;
            }
            self.smoothed[k] = s;
            self.db.push((20.0 * s.log10()) as f32);
        }
        self.last_fft = Some((frame, n));
        &self.db
    }

    pub fn set_fft_size(&mut self, n: usize) {
        if n != self.fft_size {
            self.fft_size = n;
            self.smoothed.clear();
            self.last_fft = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_scales_a_constant_source() {
        let mut g = Graph::new(48000.0, 1);
        let c = g.create("ConstantSource", 0).unwrap();
        let gain = g.create("Gain", 0).unwrap();
        g.param_mut(gain, 0).unwrap().set_value_at(0.5, 0.0, 0.0).unwrap();
        g.connect(c, 0, gain, 0);
        g.connect(gain, 0, DESTINATION, 0);
        g.node_mut(c).unwrap().sched_mut().unwrap().start = Some(0.0);
        let mut out = vec![Vec::new()];
        g.render_into(256, &mut out);
        assert!(out[0].iter().all(|x| *x == 0.5));
    }

    #[test]
    fn delay_in_a_cycle_is_held_to_a_quantum() {
        let mut g = Graph::new(48000.0, 1);
        let c = g.create("ConstantSource", 0).unwrap();
        let d = g.create("Delay", 48000).unwrap();
        let gain = g.create("Gain", 0).unwrap();
        g.connect(c, 0, gain, 0);
        g.connect(gain, 0, d, 0);
        g.connect(d, 0, gain, 0);
        g.connect(gain, 0, DESTINATION, 0);
        g.param_mut(gain, 0).unwrap().set_value_at(0.5, 0.0, 0.0).unwrap();
        g.node_mut(c).unwrap().sched_mut().unwrap().start = Some(0.0);
        let mut out = vec![Vec::new()];
        g.render_into(384, &mut out);
        assert_eq!(out[0][0], 0.5);
        assert_eq!(out[0][128], 0.75);
        assert_eq!(out[0][256], 0.875);
    }

    #[test]
    fn stereo_downmix_to_mono() {
        let src = vec![[1.0; QUANTUM], [0.0; QUANTUM]];
        let mut dst = vec![SILENT];
        mix_add(&src, &mut dst, Interp::Speakers);
        assert_eq!(dst[0][0], 0.5);
    }

    #[test]
    fn buffer_source_plays_and_ends() {
        let mut g = Graph::new(48000.0, 1);
        let s = g.create("AudioBufferSource", 0).unwrap();
        g.connect(s, 0, DESTINATION, 0);
        if let Kind::BufferSource(b) = &mut g.node_mut(s).unwrap().kind {
            b.buffer = Some(Arc::new(AudioData { rate: 48000.0, channels: vec![(0..200).map(|i| i as f32).collect()] }));
            b.sched.start = Some(0.0);
        }
        let mut out = vec![Vec::new()];
        g.render_into(256, &mut out);
        assert_eq!(out[0][199], 199.0);
        assert_eq!(out[0][200], 0.0);
        assert_eq!(g.events, vec![GraphEvent::Ended(s)]);
    }

    #[test]
    fn buffer_source_subsample_start_and_loop_bounds() {
        let sr = 32768.0;
        let mut g = Graph::new(sr, 1);
        let s = g.create("AudioBufferSource", 0).unwrap();
        g.connect(s, 0, DESTINATION, 0);
        if let Kind::BufferSource(b) = &mut g.node_mut(s).unwrap().kind {
            b.buffer = Some(Arc::new(AudioData { rate: sr, channels: vec![(0..128).map(|i| (i + 1) as f32).collect()] }));
            b.sched.start = Some(10.25 / sr);
        }
        let mut out = vec![Vec::new()];
        g.render_into(128, &mut out);
        // Frames 0..=10 are silent; frame 11 starts at sub-sample 0.75 -> 1 + 0.75 = 1.75.
        assert!(out[0][..=10].iter().all(|&x| x == 0.0));
        assert!((out[0][11] - 1.75).abs() < 1e-5, "got {}", out[0][11]);

        // Out-of-bounds loopStart > duration must fall back to [0, len] without panicking.
        let mut g2 = Graph::new(sr, 1);
        let s2 = g2.create("AudioBufferSource", 0).unwrap();
        g2.connect(s2, 0, DESTINATION, 0);
        if let Kind::BufferSource(b) = &mut g2.node_mut(s2).unwrap().kind {
            b.buffer = Some(Arc::new(AudioData { rate: sr, channels: vec![vec![0.5; 16]] }));
            b.looping = true;
            b.loop_start = 1.0; // > duration (16 / 32768)
            b.loop_end = 2.0;
            b.sched.start = Some(0.0);
        }
        let mut out2 = vec![Vec::new()];
        g2.render_into(128, &mut out2);
        assert!(out2[0].iter().all(|&x| (x - 0.5).abs() < 1e-6));
    }

    #[test]
    fn biquad_lowpass_zero_hz_is_stable_and_silent() {
        let c = dsp::biquad_coefs(BiquadType::Lowpass, 0.0, 1.0, 0.0, 48000.0);
        assert_eq!(c, [0.0, 0.0, 0.0, 0.0, 0.0]);
        let (mag, phase) = dsp::biquad_response(&c, 0.0, 48000.0);
        assert_eq!(mag, 0.0);
        assert!(phase.is_finite());
    }

    #[test]
    fn panner_coincident_source_and_listener_cone_gain() {
        let mut g = Graph::new(48000.0, 2);
        let c = g.create("ConstantSource", 0).unwrap();
        let p = g.create("Panner", 0).unwrap();
        if let Kind::Panner(pn) = &mut g.node_mut(p).unwrap().kind {
            pn.cone_inner = 30.0;
            pn.cone_outer = 60.0;
            pn.cone_outer_gain = 0.0;
        }
        g.connect(c, 0, p, 0);
        g.connect(p, 0, DESTINATION, 0);
        g.node_mut(c).unwrap().sched_mut().unwrap().start = Some(0.0);
        let mut out = vec![Vec::new(); 2];
        g.render_into(128, &mut out);
        // Source and listener are both at (0,0,0), so cone_gain must be 1.0 (not 0.0).
        let expected = std::f32::consts::FRAC_1_SQRT_2;
        assert!((out[0][0] - expected).abs() < 1e-5, "L={}", out[0][0]);
        assert!((out[1][0] - expected).abs() < 1e-5, "R={}", out[1][0]);
    }

    #[test]
    fn buffer_source_null_ends_immediately_and_unstarted_is_mono() {
        let mut g = Graph::new(48000.0, 2);
        let s = g.create("AudioBufferSource", 0).unwrap();
        if let Kind::BufferSource(b) = &mut g.node_mut(s).unwrap().kind {
            b.buffer = Some(Arc::new(AudioData { rate: 48000.0, channels: vec![vec![1.0; 128], vec![0.0; 128]] }));
        }
        g.render_quantum();
        assert_eq!(g.node(s).unwrap().outputs[0].len(), 1, "unstarted stereo source outputs 1 channel");

        let s2 = g.create("AudioBufferSource", 0).unwrap();
        g.node_mut(s2).unwrap().sched_mut().unwrap().start = Some(5.0);
        g.render_quantum();
        assert!(g.events.contains(&GraphEvent::Ended(s2)), "null buffer source ends immediately before scheduled start");
    }

    #[test]
    fn buffer_source_negative_rate_clamps_offset_and_loop_start() {
        let sr = 44100.0;
        let mut g = Graph::new(sr, 1);
        let s = g.create("AudioBufferSource", 0).unwrap();
        g.connect(s, 0, DESTINATION, 0);
        g.param_mut(s, 0).unwrap().set_value_at(-1.0, 0.0, 0.0).unwrap();
        if let Kind::BufferSource(b) = &mut g.node_mut(s).unwrap().kind {
            b.buffer = Some(Arc::new(AudioData { rate: sr, channels: vec![vec![1.0, 2.0, 3.0, 4.0]] }));
            b.offset = 10.0 / sr;
            b.sched.start = Some(0.0);
        }
        let mut out = vec![Vec::new()];
        g.render_into(4, &mut out);
        assert_eq!(&out[0][..4], &[0.0, 4.0, 3.0, 2.0]);

        let mut g2 = Graph::new(sr, 1);
        let s2 = g2.create("AudioBufferSource", 0).unwrap();
        g2.connect(s2, 0, DESTINATION, 0);
        g2.param_mut(s2, 0).unwrap().set_value_at(-1.0, 0.0, 0.0).unwrap();
        if let Kind::BufferSource(b) = &mut g2.node_mut(s2).unwrap().kind {
            b.buffer = Some(Arc::new(AudioData { rate: sr, channels: vec![vec![1.0, 2.0, 3.0, 4.0]] }));
            b.looping = true;
            b.loop_start = -1.0 / sr;
            b.loop_end = 2.0 / sr;
            b.offset = 3.0 / sr;
            b.sched.start = Some(0.0);
        }
        let mut out2 = vec![Vec::new()];
        g2.render_into(8, &mut out2);
        assert_eq!(&out2[0][..8], &[4.0, 3.0, 2.0, 1.0, 2.0, 1.0, 2.0, 1.0]);
    }

    #[test]
    fn delay_outputs_mono_while_reading_unfilled_ring() {
        let sr = 32768.0;
        let mut g = Graph::new(sr, 2);
        let m = g.create("ChannelMerger", 2).unwrap();
        let d = g.create("Delay", 1024).unwrap();
        g.param_mut(d, 0).unwrap().set_value_at(256.0 / sr, 0.0, 0.0).unwrap();
        g.connect(m, 0, d, 0);
        g.render_quantum();
        assert_eq!(g.node(d).unwrap().outputs[0].len(), 1, "unfilled delay outputs 1 channel");
        g.render_quantum();
        g.render_quantum();
        assert_eq!(g.node(d).unwrap().outputs[0].len(), 2, "filled stereo delay outputs 2 channels");
    }

    #[test]
    fn compressor_reduction_excludes_makeup_gain() {
        let mut g = Graph::new(48000.0, 1);
        let c = g.create("DynamicsCompressor", 0).unwrap();
        g.connect(c, 0, DESTINATION, 0);
        g.render_quantum();
        if let Kind::Compressor(comp) = &g.node(c).unwrap().kind {
            assert_eq!(comp.reduction, 0.0);
        } else {
            panic!("expected compressor");
        }
    }

    #[test]
    fn panner_hrtf_distinguishes_elevation() {
        let mut g = Graph::new(48000.0, 2);
        let src = g.create("ConstantSource", 0).unwrap();
        let p_up = g.create("Panner", 0).unwrap();
        let p_down = g.create("Panner", 0).unwrap();
        for p in [p_up, p_down] {
            if let Kind::Panner(pn) = &mut g.node_mut(p).unwrap().kind {
                pn.hrtf = true;
                pn.rolloff = 0.0;
            }
            g.connect(src, 0, p, 0);
        }
        g.param_mut(p_up, 1).unwrap().set_value_at(1.0, 0.0, 0.0).unwrap();
        g.param_mut(p_up, 2).unwrap().set_value_at(-1.0, 0.0, 0.0).unwrap();
        g.param_mut(p_down, 1).unwrap().set_value_at(-1.0, 0.0, 0.0).unwrap();
        g.param_mut(p_down, 2).unwrap().set_value_at(-1.0, 0.0, 0.0).unwrap();
        g.node_mut(src).unwrap().sched_mut().unwrap().start = Some(0.0);
        g.render_quantum();
        let up_l = g.node(p_up).unwrap().outputs[0][0][0];
        let down_l = g.node(p_down).unwrap().outputs[0][0][0];
        assert!(up_l > 0.0 && down_l > 0.0 && (up_l - down_l).abs() > 0.05, "up={up_l} down={down_l}");
    }
}

/// PannerNode with equal-power panning, distance and cone gains (spec
/// "Spatialization": azimuth and elevation, "equalpower" panning, distance
/// effects, sound cones).
fn process_panner(p: &Panner, params: &[Param], listener: &[Block], input: &Bus, out: &mut Bus) {
    set_channels(out, 2);
    let lv = |i: usize, k: usize, d: f64| listener.get(i).map_or(d, |b| b[k] as f64);
    type V = [f64; 3];
    let sub = |a: V, b: V| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let dot = |a: V, b: V| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross = |a: V, b: V| [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
    let mag = |a: V| dot(a, a).sqrt();
    let norm = |a: V| {
        let m = mag(a);
        if m == 0.0 { a } else { [a[0] / m, a[1] / m, a[2] / m] }
    };
    let half_pi = std::f64::consts::FRAC_PI_2;
    for k in 0..QUANTUM {
        let pos = [params[0].buf[k] as f64, params[1].buf[k] as f64, params[2].buf[k] as f64];
        let ori = [params[3].buf[k] as f64, params[4].buf[k] as f64, params[5].buf[k] as f64];
        let lpos = [lv(0, k, 0.0), lv(1, k, 0.0), lv(2, k, 0.0)];
        let fwd = [lv(3, k, 0.0), lv(4, k, 0.0), lv(5, k, -1.0)];
        let up = [lv(6, k, 0.0), lv(7, k, 1.0), lv(8, k, 0.0)];
        // Azimuth and elevation.
        let sl = norm(sub(pos, lpos));
        let mut azimuth = 0.0;
        let mut elevation = 0.0;
        let right = cross(fwd, up);
        if mag(sl) != 0.0 && mag(right) != 0.0 {
            let rn = norm(right);
            let fwn = norm(fwd);
            let upn = cross(rn, fwn);
            let up_proj = dot(sl, upn);
            elevation = up_proj.clamp(-1.0, 1.0).asin();
            let projected = norm(sub(sl, [upn[0] * up_proj, upn[1] * up_proj, upn[2] * up_proj]));
            azimuth = 180.0 * dot(projected, rn).clamp(-1.0, 1.0).acos() / std::f64::consts::PI;
            if dot(projected, fwn) < 0.0 {
                azimuth = 360.0 - azimuth;
            }
            azimuth = if (0.0..=270.0).contains(&azimuth) { 90.0 - azimuth } else { 450.0 - azimuth };
        }
        let mut az = azimuth.clamp(-180.0, 180.0);
        if az < -90.0 {
            az = -180.0 - az;
        } else if az > 90.0 {
            az = 180.0 - az;
        }
        // Distance gain.
        let d = mag(sub(pos, lpos));
        let (dref, dmax) = (p.ref_distance, p.max_distance);
        let distance_gain = match p.distance_model {
            DistanceModel::Linear => {
                let f = p.rolloff.clamp(0.0, 1.0);
                let (r, m) = (dref.min(dmax), dref.max(dmax));
                if r == m { 1.0 - f } else { 1.0 - f * (d.clamp(r, m) - r) / (m - r) }
            }
            DistanceModel::Inverse => {
                if dref == 0.0 { 0.0 } else { dref / (dref + p.rolloff * (d.max(dref) - dref)) }
            }
            DistanceModel::Exponential => {
                if dref == 0.0 { 0.0 } else { (d.max(dref) / dref).powf(-p.rolloff) }
            }
        };
        // Cone gain.
        let to_listener_raw = sub(lpos, pos);
        let cone_gain = if mag(ori) == 0.0 || mag(to_listener_raw) == 0.0 || (p.cone_inner == 360.0 && p.cone_outer == 360.0) {
            1.0
        } else {
            let to_listener = norm(to_listener_raw);
            let angle = (180.0 * dot(to_listener, norm(ori)).clamp(-1.0, 1.0).acos() / std::f64::consts::PI).abs();
            let (inner, outer) = (p.cone_inner.abs() / 2.0, p.cone_outer.abs() / 2.0);
            if angle <= inner {
                1.0
            } else if angle >= outer {
                p.cone_outer_gain
            } else {
                let x = (angle - inner) / (outer - inner);
                (1.0 - x) + p.cone_outer_gain * x
            }
        };
        let hrtf_elev_gain = if p.hrtf { 0.85 + 0.15 * (elevation / half_pi) } else { 1.0 };
        let total = distance_gain * cone_gain * hrtf_elev_gain;
        if input.len() < 2 {
            let x = (az + 90.0) / 180.0;
            let v = input[0][k] as f64;
            out[0][k] = (v * (x * half_pi).cos() * total) as f32;
            out[1][k] = (v * (x * half_pi).sin() * total) as f32;
        } else {
            let x = if az <= 0.0 { (az + 90.0) / 90.0 } else { az / 90.0 };
            let (gl, gr) = ((x * half_pi).cos(), (x * half_pi).sin());
            let (l, r) = (input[0][k] as f64, input[1][k] as f64);
            let (ol, or) = if az <= 0.0 { (l + r * gl, r * gr) } else { (l * gl, r + l * gr) };
            out[0][k] = (ol * total) as f32;
            out[1][k] = (or * total) as f32;
        }
    }
}
