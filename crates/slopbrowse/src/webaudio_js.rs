//! `__webaudio`: the native side of `webaudio.js`. Each `BaseAudioContext`
//! holds a handle object whose Rust payload is a [`Ctx`]: its rendering
//! graph (`webaudio/`) and, for an `AudioContext`, the thread that renders
//! it into the audio output (`audio.rs`, the same path `<audio>` takes,
//! brokered out of the sandbox). Dropping the handle (the page goes away)
//! stops the thread and closes the output.
//!
//! Sample data crosses as `Uint8Array`s of little-endian `f32`s, which the
//! script side views as `Float32Array`s. Errors come back as strings that
//! the script side turns into the right exception.

use crate::audio::AudioOutput;
use crate::webaudio::dsp::{self, BiquadType, WaveTables};
use crate::webaudio::param::Param;
use crate::webaudio::{AudioData, Block, Bus, CountMode, Graph, GraphEvent, Interp, Kind, WorkletRequest, QUANTUM};
use slop_js::{Runtime, Value};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// The WPT runner lets contexts start without a user gesture, as browsers
/// under test are configured to (their autoplay policy switched off).
pub static AUTOPLAY_ALLOWED: AtomicBool = AtomicBool::new(false);
/// Render into a silent real-time output (the WPT runner).
pub static QUIET: AtomicBool = AtomicBool::new(false);

/// How far ahead of the device the render thread keeps the output fed.
const AHEAD_SECONDS: f64 = 0.04;

struct Realtime {
    output: Arc<AudioOutput>,
    stop: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Realtime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
        self.output.pause();
    }
}

pub struct Ctx {
    graph: Arc<Mutex<Graph>>,
    channels: usize,
    realtime: RefCell<Option<Realtime>>,
}

fn lock(g: &Mutex<Graph>) -> MutexGuard<'_, Graph> {
    g.lock().unwrap_or_else(|e| e.into_inner())
}

fn open_output(rate: u32, channels: u16) -> Option<AudioOutput> {
    let silent = cfg!(test) || QUIET.load(Ordering::Relaxed) || crate::media::SILENT.load(Ordering::Relaxed) || std::env::var_os("SLOP_NO_AUDIO").is_some();
    if silent {
        AudioOutput::open_null(rate, channels, 48_000, crate::audio::NullClock::RealTime).ok()
    } else {
        AudioOutput::open_or_null(rate, channels).ok()
    }
}

impl Ctx {
    /// Start (or restart) rendering into the device.
    fn start(&self) -> Result<(), String> {
        let mut rt = self.realtime.borrow_mut();
        if rt.is_none() {
            let rate = lock(&self.graph).sample_rate as u32;
            let output = Arc::new(open_output(rate, self.channels as u16).ok_or("no audio output")?);
            let stop = Arc::new(AtomicBool::new(false));
            let running = Arc::new(AtomicBool::new(true));
            let (g, o, s, r) = (self.graph.clone(), output.clone(), stop.clone(), running.clone());
            let channels = self.channels;
            let thread = std::thread::Builder::new()
                .name("webaudio".into())
                .spawn(move || render_thread(g, o, s, r, channels))
                .map_err(|e| e.to_string())?;
            *rt = Some(Realtime { output, stop, running, thread: Some(thread) });
        }
        let r = rt.as_ref().unwrap();
        r.running.store(true, Ordering::SeqCst);
        r.output.play();
        if let Some(t) = &r.thread {
            t.thread().unpark();
        }
        Ok(())
    }

    fn suspend(&self) {
        if let Some(r) = self.realtime.borrow().as_ref() {
            r.running.store(false, Ordering::SeqCst);
            r.output.pause();
        }
    }

    fn close(&self) {
        self.realtime.borrow_mut().take();
    }
}

/// Keep the output about [`AHEAD_SECONDS`] ahead: render quanta while it
/// holds less, then sleep a little.
fn render_thread(graph: Arc<Mutex<Graph>>, output: Arc<AudioOutput>, stop: Arc<AtomicBool>, running: Arc<AtomicBool>, channels: usize) {
    let sink = output.sink();
    let rate = lock(&graph).sample_rate;
    let ahead = (rate * AHEAD_SECONDS) as usize;
    let mut buf = vec![0.0f32; QUANTUM * channels];
    while !stop.load(Ordering::SeqCst) {
        if !running.load(Ordering::SeqCst) {
            std::thread::park_timeout(Duration::from_millis(50));
            continue;
        }
        while sink.queued_frames() < ahead && running.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
            {
                let mut g = lock(&graph);
                let bus = g.render_quantum();
                for k in 0..QUANTUM {
                    for c in 0..channels {
                        buf[k * channels + c] = bus.get(c).map_or(0.0, |b| b[k]);
                    }
                }
            }
            sink.push(&buf);
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

/// A PeriodicWave's tables.
struct Wave(Arc<WaveTables>);
/// An AudioBuffer's acquired contents.
struct Data(Arc<AudioData>);

fn num(rt: &mut Runtime, args: &[Value], i: usize) -> f64 {
    args.get(i).map_or(f64::NAN, |v| rt.to_number(v))
}

fn idx(rt: &mut Runtime, args: &[Value], i: usize) -> usize {
    let n = num(rt, args, i);
    if n.is_finite() && n >= 0.0 { n as usize } else { 0 }
}

/// `-1` (or anything negative) means "any".
fn opt_idx(rt: &mut Runtime, args: &[Value], i: usize) -> Option<usize> {
    let n = num(rt, args, i);
    if n.is_finite() && n >= 0.0 { Some(n as usize) } else { None }
}

fn floats(rt: &mut Runtime, v: &Value) -> Vec<f32> {
    match rt.buffer_source_bytes(v) {
        Some(b) => b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect(),
        None => rt.array_to_vec(v).unwrap_or_default().iter().map(|x| rt.to_number(x) as f32).collect(),
    }
}

fn to_bytes(rt: &mut Runtime, data: &[f32]) -> Result<Value, Value> {
    let mut bytes = Vec::with_capacity(data.len() * 4);
    for x in data {
        bytes.extend_from_slice(&x.to_le_bytes());
    }
    rt.new_uint8_array(bytes)
}

fn worklet_req_to_js(rt: &mut Runtime, req: &WorkletRequest) -> Result<Vec<Value>, Value> {
    let mut inputs = Vec::with_capacity(req.inputs.len());
    for inp in &req.inputs {
        let mut chs = Vec::with_capacity(inp.len());
        for blk in inp {
            chs.push(to_bytes(rt, blk)?);
        }
        inputs.push(rt.new_array(chs));
    }
    let out_ch: Vec<Value> = req.out_channels.iter().map(|&n| Value::Number(n as f64)).collect();
    let mut params = Vec::with_capacity(req.params.len());
    for (_, vals) in &req.params {
        params.push(to_bytes(rt, vals)?);
    }
    Ok(vec![
        Value::Number(req.id as f64),
        Value::Number(req.frame as f64),
        rt.new_array(inputs),
        rt.new_array(out_ch),
        rt.new_array(params),
    ])
}

fn js_to_worklet_outputs(rt: &mut Runtime, v: &Value) -> Vec<Bus> {
    let Ok(outs) = rt.array_to_vec(v) else { return Vec::new() };
    let mut buses = Vec::with_capacity(outs.len());
    for out in &outs {
        let Ok(chs) = rt.array_to_vec(out) else {
            buses.push(Vec::new());
            continue;
        };
        let mut bus = Vec::with_capacity(chs.len());
        for ch in &chs {
            let mut blk: Block = [0.0; QUANTUM];
            let data = floats(rt, ch);
            let n = data.len().min(QUANTUM);
            blk[..n].copy_from_slice(&data[..n]);
            bus.push(blk);
        }
        buses.push(bus);
    }
    buses
}

fn err(msg: &str) -> Result<Value, Value> {
    Ok(Value::str(msg))
}

pub(crate) fn install_webaudio(rt: &mut Runtime, o: &Value) {
    macro_rules! native {
        ($name:literal, $arity:literal, |$rt:ident, $args:ident| $body:expr) => {{
            rt.define_method(o, $name, $arity, move |$rt, _this, $args| $body);
        }};
    }
    macro_rules! ctx {
        ($rt:ident, $args:ident) => {
            match $args.first().and_then(|v| $rt.host_data::<Ctx>(v)) {
                Some(c) => c,
                None => return Ok(Value::Undefined),
            }
        };
    }

    // create(sampleRate, channels) -> handle
    native!("create", 2, |rt, args| {
        let rate = num(rt, args, 0);
        let channels = idx(rt, args, 1).clamp(1, 32);
        let ctx = Ctx { graph: Arc::new(Mutex::new(Graph::new(rate, channels))), channels, realtime: RefCell::new(None) };
        Ok(rt.new_host_object(&Value::Null, Rc::new(ctx)))
    });
    native!("autoplayAllowed", 0, |_rt, _args| {
        Ok(Value::Bool(AUTOPLAY_ALLOWED.load(Ordering::Relaxed) || crate::media::autoplay_policy() == crate::media::AutoplayPolicy::Allow))
    });
    native!("time", 1, |rt, args| {
        let c = ctx!(rt, args);
        let t = lock(&c.graph).current_time();
        Ok(Value::Number(t))
    });
    native!("frame", 1, |rt, args| {
        let c = ctx!(rt, args);
        let f = lock(&c.graph).frame;
        Ok(Value::Number(f as f64))
    });
    // Output position as heard, in seconds of context time (getOutputTimestamp).
    native!("heard", 1, |rt, args| {
        let c = ctx!(rt, args);
        let t = c.realtime.borrow().as_ref().map_or(0.0, |r| r.output.position_seconds());
        Ok(Value::Number(t))
    });
    native!("start", 1, |rt, args| {
        let c = ctx!(rt, args);
        match c.start() {
            Ok(()) => Ok(Value::Undefined),
            Err(e) => err(&e),
        }
    });
    native!("suspend", 1, |rt, args| {
        let c = ctx!(rt, args);
        c.suspend();
        Ok(Value::Undefined)
    });
    native!("close", 1, |rt, args| {
        let c = ctx!(rt, args);
        c.close();
        Ok(Value::Undefined)
    });
    // node(h, kind, n) -> id, or undefined for an unknown kind.
    native!("node", 3, |rt, args| {
        let c = ctx!(rt, args);
        let kind = args.get(1).map(|v| rt.to_string(v)).unwrap_or_default();
        let n = idx(rt, args, 2);
        let id = lock(&c.graph).create(&kind, n);
        Ok(id.map_or(Value::Undefined, |i| Value::Number(i as f64)))
    });
    native!("iir", 3, |rt, args| {
        let c = ctx!(rt, args);
        let b: Vec<f64> = rt.array_to_vec(&args[1]).unwrap_or_default().iter().map(|x| rt.to_number(x)).collect();
        let a: Vec<f64> = rt.array_to_vec(&args[2]).unwrap_or_default().iter().map(|x| rt.to_number(x)).collect();
        let id = lock(&c.graph).create_iir(b, a);
        Ok(Value::Number(id as f64))
    });
    native!("script", 4, |rt, args| {
        let c = ctx!(rt, args);
        let (size, i, o) = (idx(rt, args, 1), idx(rt, args, 2), idx(rt, args, 3));
        let id = lock(&c.graph).create_script(size, i, o);
        Ok(Value::Number(id as f64))
    });
    // worklet(h, nIn, nOut, outChannels, paramDefs) -> id
    native!("worklet", 5, |rt, args| {
        let c = ctx!(rt, args);
        let (n_in, n_out) = (idx(rt, args, 1), idx(rt, args, 2));
        let out_ch_vals = args.get(3).and_then(|v| rt.array_to_vec(v).ok()).unwrap_or_default();
        let out_channels: Vec<Option<usize>> = (0..n_out)
            .map(|i| {
                out_ch_vals.get(i).and_then(|v| {
                    if v.is_nullish() {
                        None
                    } else {
                        let n = rt.to_number(v);
                        if n.is_finite() && n >= 1.0 { Some(n as usize) } else { None }
                    }
                })
            })
            .collect();
        let param_defs = args.get(4).and_then(|v| rt.array_to_vec(v).ok()).unwrap_or_default();
        let mut params = Vec::with_capacity(param_defs.len());
        for def in &param_defs {
            if let Ok(d) = rt.array_to_vec(def) {
                let default = d.first().map_or(0.0, |v| rt.to_number(v)) as f32;
                let min = d.get(1).map_or(-f32::MAX, |v| rt.to_number(v) as f32);
                let max = d.get(2).map_or(f32::MAX, |v| rt.to_number(v) as f32);
                let a_rate = d.get(3).is_none_or(|v| rt.to_bool(v));
                params.push(Param::new(default, min, max, a_rate));
            }
        }
        let id = lock(&c.graph).create_worklet(n_in, n_out, out_channels, params);
        Ok(Value::Number(id as f64))
    });
    native!("release", 2, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        lock(&c.graph).release(id);
        Ok(Value::Undefined)
    });
    native!("liveNodes", 1, |rt, args| {
        let c = ctx!(rt, args);
        let n = lock(&c.graph).live_nodes();
        Ok(Value::Number(n as f64))
    });
    // connect(h, from, output, to, input, param): param >= 0 connects to a parameter.
    native!("connect", 6, |rt, args| {
        let c = ctx!(rt, args);
        let (from, out, to, input) = (idx(rt, args, 1), idx(rt, args, 2), idx(rt, args, 3), idx(rt, args, 4));
        let param = opt_idx(rt, args, 5);
        let mut g = lock(&c.graph);
        match param {
            Some(p) => g.connect_param(from, out, to, p),
            None => g.connect(from, out, to, input),
        }
        Ok(Value::Undefined)
    });
    // disconnect(h, from, output?, to?, input?, param?) -> whether anything went.
    native!("disconnect", 6, |rt, args| {
        let c = ctx!(rt, args);
        let from = idx(rt, args, 1);
        let (out, to, input, param) = (opt_idx(rt, args, 2), opt_idx(rt, args, 3), opt_idx(rt, args, 4), opt_idx(rt, args, 5));
        let any = lock(&c.graph).disconnect(from, out, to, input, param);
        Ok(Value::Bool(any))
    });
    native!("isConnected", 6, |rt, args| {
        let c = ctx!(rt, args);
        let from = idx(rt, args, 1);
        let (out, to, input, param) = (opt_idx(rt, args, 2), idx(rt, args, 3), opt_idx(rt, args, 4), opt_idx(rt, args, 5));
        let any = lock(&c.graph).is_connected(from, out, to, input, param);
        Ok(Value::Bool(any))
    });
    // channels(h, id, count, mode, interpretation)
    native!("channels", 5, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let count = idx(rt, args, 2);
        let mode = args.get(3).map(|v| rt.to_string(v)).unwrap_or_default();
        let interp = args.get(4).map(|v| rt.to_string(v)).unwrap_or_default();
        if let Some(n) = lock(&c.graph).node_mut(id) {
            n.channel_count = count.max(1);
            n.mode = match mode.as_str() {
                "clamped-max" => CountMode::ClampedMax,
                "explicit" => CountMode::Explicit,
                _ => CountMode::Max,
            };
            n.interp = if interp == "discrete" { Interp::Discrete } else { Interp::Speakers };
        }
        Ok(Value::Undefined)
    });
    native!("paramValue", 3, |rt, args| {
        let c = ctx!(rt, args);
        let (id, i) = (idx(rt, args, 1), idx(rt, args, 2));
        let v = lock(&c.graph).param_mut(id, i).map_or(0.0, |p| p.current);
        Ok(Value::Number(v as f64))
    });
    native!("paramRate", 4, |rt, args| {
        let c = ctx!(rt, args);
        let (id, i) = (idx(rt, args, 1), idx(rt, args, 2));
        let a = args.get(3).is_some_and(|v| rt.to_bool(v));
        if let Some(p) = lock(&c.graph).param_mut(id, i) {
            p.a_rate = a;
        }
        Ok(Value::Undefined)
    });
    // automate(h, id, index, op, a, b, c): 0 value setter, 1 setValueAtTime,
    // 2 linear ramp, 3 exponential ramp, 4 setTargetAtTime, 5 cancel,
    // 6 cancelAndHold. Returns "overlap" for a NotSupportedError.
    native!("automate", 7, |rt, args| {
        let c = ctx!(rt, args);
        let (id, i, op) = (idx(rt, args, 1), idx(rt, args, 2), idx(rt, args, 3));
        let (a, b, cc) = (num(rt, args, 4), num(rt, args, 5), num(rt, args, 6));
        let mut g = lock(&c.graph);
        let now = g.current_time();
        let Some(p) = g.param_mut(id, i) else { return Ok(Value::Undefined) };
        let r = match op {
            0 => {
                let r = p.set_value_at(a, now, now);
                if r.is_ok() {
                    p.current = (a as f32).clamp(p.min, p.max);
                }
                r
            }
            1 => p.set_value_at(a, b, now),
            2 => p.ramp(a, b, now, false),
            3 => p.ramp(a, b, now, true),
            4 => p.set_target(a, b, cc, now),
            5 => {
                p.cancel(a, now);
                Ok(())
            }
            _ => {
                p.cancel_and_hold(a, now);
                Ok(())
            }
        };
        match r {
            Ok(()) => Ok(Value::Undefined),
            Err(_) => err("overlap"),
        }
    });
    native!("curve", 6, |rt, args| {
        let c = ctx!(rt, args);
        let (id, i) = (idx(rt, args, 1), idx(rt, args, 2));
        let values = floats(rt, &args[3]);
        let (t, d) = (num(rt, args, 4), num(rt, args, 5));
        let mut g = lock(&c.graph);
        let now = g.current_time();
        let Some(p) = g.param_mut(id, i) else { return Ok(Value::Undefined) };
        match p.set_curve(values, t, d, now) {
            Ok(()) => Ok(Value::Undefined),
            Err(_) => err("overlap"),
        }
    });
    // schedule(h, id, which, time): which 0 = start, 1 = stop.
    native!("schedule", 4, |rt, args| {
        let c = ctx!(rt, args);
        let (id, which) = (idx(rt, args, 1), idx(rt, args, 2));
        let t = num(rt, args, 3);
        let mut g = lock(&c.graph);
        let now = g.current_time();
        if let Some(s) = g.node_mut(id).and_then(|n| n.sched_mut()) {
            if which == 0 {
                s.start = Some(t.max(now));
            } else {
                s.stop = Some(t.max(now));
            }
        }
        Ok(Value::Undefined)
    });
    // sourceStart(h, id, when, offset, duration)
    native!("sourceStart", 5, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let (when, offset, duration) = (num(rt, args, 2), num(rt, args, 3), num(rt, args, 4));
        let mut g = lock(&c.graph);
        let now = g.current_time();
        if let Some(Kind::BufferSource(b)) = g.node_mut(id).map(|n| &mut n.kind) {
            b.sched.start = Some(when.max(now));
            b.offset = offset;
            b.duration = if duration.is_nan() { f64::INFINITY } else { duration };
        }
        Ok(Value::Undefined)
    });
    // sourceLoop(h, id, loop, loopStart, loopEnd)
    native!("sourceLoop", 5, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let looping = args.get(2).is_some_and(|v| rt.to_bool(v));
        let (s, e) = (num(rt, args, 3), num(rt, args, 4));
        if let Some(Kind::BufferSource(b)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            b.looping = looping;
            b.loop_start = s;
            b.loop_end = e;
        }
        Ok(Value::Undefined)
    });
    // bufferData(rate, [Float32Array...]) -> data handle
    native!("bufferData", 2, |rt, args| {
        let rate = num(rt, args, 0);
        let list = args.get(1).map(|v| rt.array_to_vec(v).unwrap_or_default()).unwrap_or_default();
        let channels = list.iter().map(|v| floats(rt, v)).collect();
        Ok(rt.new_host_object(&Value::Null, Rc::new(Data(Arc::new(AudioData { rate, channels })))))
    });
    native!("setBuffer", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let data = args.get(2).and_then(|v| rt.host_data::<Data>(v)).map(|d| d.0.clone());
        if let Some(Kind::BufferSource(b)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            b.buffer = data;
        }
        Ok(Value::Undefined)
    });
    // convolverBuffer(h, id, data handle or null, normalize)
    native!("convolverBuffer", 4, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let data = args.get(2).and_then(|v| rt.host_data::<Data>(v)).map(|d| d.0.clone());
        let normalize = args.get(3).is_some_and(|v| rt.to_bool(v));
        if let Some(Kind::Convolver(cv)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            cv.set_impulse(data.as_deref(), normalize);
        }
        Ok(Value::Undefined)
    });
    // panner(h, id, hrtf, distanceModel, refDistance, maxDistance, rolloff, coneInner, coneOuter, coneOuterGain)
    native!("panner", 10, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let hrtf = args.get(2).is_some_and(|v| rt.to_bool(v));
        let model = args.get(3).map(|v| rt.to_string(v)).unwrap_or_default();
        let v: Vec<f64> = (4..10).map(|i| num(rt, args, i)).collect();
        if let Some(Kind::Panner(p)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            p.hrtf = hrtf;
            p.distance_model = match model.as_str() {
                "linear" => crate::webaudio::DistanceModel::Linear,
                "exponential" => crate::webaudio::DistanceModel::Exponential,
                _ => crate::webaudio::DistanceModel::Inverse,
            };
            p.ref_distance = v[0];
            p.max_distance = v[1];
            p.rolloff = v[2];
            p.cone_inner = v[3];
            p.cone_outer = v[4];
            p.cone_outer_gain = v[5];
        }
        Ok(Value::Undefined)
    });
    // wave(real, imag, normalize) -> wave handle
    native!("wave", 3, |rt, args| {
        let real = floats(rt, &args[0]);
        let imag = floats(rt, &args[1]);
        let normalize = args.get(2).is_some_and(|v| rt.to_bool(v));
        Ok(rt.new_host_object(&Value::Null, Rc::new(Wave(Arc::new(WaveTables::new(&real, &imag, normalize))))))
    });
    // oscType(h, id, type or wave handle)
    native!("oscType", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let (tables, sine) = match args.get(2).and_then(|v| rt.host_data::<Wave>(v)) {
            Some(w) => (w.0.clone(), false),
            None => {
                let t = args.get(2).map(|v| rt.to_string(v)).unwrap_or_default();
                (dsp::builtin_tables(&t), t == "sine")
            }
        };
        lock(&c.graph).set_oscillator_wave(id, tables, sine);
        Ok(Value::Undefined)
    });
    native!("biquadType", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let t = args.get(2).map(|v| rt.to_string(v)).unwrap_or_default();
        if let (Some(kind), Some(Kind::Biquad(b))) = (BiquadType::parse(&t), lock(&c.graph).node_mut(id).map(|n| &mut n.kind)) {
            b.kind = kind;
        }
        Ok(Value::Undefined)
    });
    // response(h, id, frequencies) -> [magnitudes, phases] as f32 bytes
    native!("response", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let freqs = floats(rt, &args[2]);
        let (mut mag, mut phase) = (Vec::with_capacity(freqs.len()), Vec::with_capacity(freqs.len()));
        {
            let mut g = lock(&c.graph);
            let sr = g.sample_rate;
            let now = g.current_time();
            let Some(n) = g.node_mut(id) else { return Ok(Value::Undefined) };
            // The parameters as they are now (k-rate).
            let vals: Vec<f64> = n.params.iter_mut().map(|p| p.value_now(now)).collect();
            let coefs = match &n.kind {
                Kind::Biquad(b) => {
                    let f = vals[0] * (vals[1] / 1200.0).exp2();
                    Some(dsp::biquad_coefs(b.kind, f.clamp(0.0, sr / 2.0), vals[2], vals[3], sr))
                }
                _ => None,
            };
            for f in freqs {
                let f = f as f64;
                let (m, p) = if !(0.0..=sr / 2.0).contains(&f) {
                    (f64::NAN, f64::NAN)
                } else {
                    match (&coefs, &n.kind) {
                        (Some(c), _) => dsp::biquad_response(c, f, sr),
                        (None, Kind::Iir(i)) => dsp::iir_response(&i.b, &i.a, f, sr),
                        _ => (f64::NAN, f64::NAN),
                    }
                };
                mag.push(m as f32);
                phase.push(p as f32);
            }
        }
        let m = to_bytes(rt, &mag)?;
        let p = to_bytes(rt, &phase)?;
        Ok(rt.new_array(vec![m, p]))
    });
    // analyser(h, id, fftSize, minDb, maxDb, smoothing)
    native!("analyser", 6, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let size = idx(rt, args, 2);
        let (min, max, s) = (num(rt, args, 3), num(rt, args, 4), num(rt, args, 5));
        if let Some(Kind::Analyser(a)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            a.set_fft_size(size);
            a.min_db = min;
            a.max_db = max;
            a.smoothing = s;
        }
        Ok(Value::Undefined)
    });
    // analyserData(h, id, frequency) -> f32 bytes (time domain, or dB)
    native!("analyserData", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let freq = args.get(2).is_some_and(|v| rt.to_bool(v));
        let data = {
            let mut g = lock(&c.graph);
            let frame = g.frame;
            match g.node_mut(id).map(|n| &mut n.kind) {
                Some(Kind::Analyser(a)) => {
                    if freq {
                        a.frequency_db(frame).to_vec()
                    } else {
                        a.time_data()
                    }
                }
                _ => Vec::new(),
            }
        };
        to_bytes(rt, &data)
    });
    native!("reduction", 2, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let r = match lock(&c.graph).node(id).map(|n| &n.kind) {
            Some(Kind::Compressor(c)) => c.reduction,
            _ => 0.0,
        };
        Ok(Value::Number(r as f64))
    });
    native!("compressorMakeup", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let auto = args.get(2).is_some_and(|v| rt.to_bool(v));
        if let Some(n) = lock(&c.graph).node_mut(id) {
            if let Kind::Compressor(c) = &mut n.kind {
                c.auto_makeup = auto;
            }
            if !auto {
                n.params[5].current = 0.0;
            }
        }
        Ok(Value::Undefined)
    });
    native!("shaperCurve", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let curve = args.get(2).filter(|v| !v.is_nullish()).map(|v| floats(rt, v));
        if let Some(Kind::WaveShaper(s)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            s.curve = curve;
        }
        Ok(Value::Undefined)
    });
    // render(h, frames, workletCb?) -> [f32 bytes per channel] (offline contexts)
    native!("render", 3, |rt, args| {
        let c = ctx!(rt, args);
        let frames = idx(rt, args, 1);
        let cb = args.get(2).filter(|v| !v.is_nullish()).cloned();
        let mut out = vec![Vec::with_capacity(frames); c.channels];
        if let Some(cb) = cb {
            let mut done = 0;
            while done < frames {
                let steps = lock(&c.graph).begin_quantum();
                for step in steps {
                    let req = lock(&c.graph).run_step(step, true);
                    if let Some(req) = req {
                        let js_args = worklet_req_to_js(rt, &req)?;
                        let ret = rt.call_value(&cb, &Value::Undefined, &js_args).unwrap_or(Value::Undefined);
                        let buses = js_to_worklet_outputs(rt, &ret);
                        lock(&c.graph).finish_worklet(req.id, buses);
                    }
                }
                let n = (frames - done).min(QUANTUM);
                {
                    let mut g = lock(&c.graph);
                    let bus = g.end_quantum();
                    for (ch_idx, ch) in out.iter_mut().enumerate() {
                        if let Some(src) = bus.get(ch_idx) {
                            ch.extend_from_slice(&src[..n]);
                        } else {
                            ch.resize(ch.len() + n, 0.0);
                        }
                    }
                }
                done += QUANTUM;
            }
        } else {
            lock(&c.graph).render_into(frames, &mut out);
        }
        let mut list = Vec::with_capacity(out.len());
        for ch in &out {
            list.push(to_bytes(rt, ch)?);
        }
        Ok(rt.new_array(list))
    });
    // workletTake(h, id) -> [id, frame, inputs, outChannels, params] or null (real-time contexts)
    native!("workletTake", 2, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let req = match lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            Some(Kind::Worklet(w)) => w.ready.pop_front(),
            _ => None,
        };
        let Some(req) = req else { return Ok(Value::Null) };
        let vals = worklet_req_to_js(rt, &req)?;
        Ok(rt.new_array(vals))
    });
    // workletPut(h, id, outputs) (real-time contexts)
    native!("workletPut", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let buses = args.get(2).map(|v| js_to_worklet_outputs(rt, v)).unwrap_or_default();
        if let Some(Kind::Worklet(w)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            w.output.push_back(buses);
            while w.output.len() > 8 {
                w.output.pop_front();
            }
        }
        Ok(Value::Undefined)
    });
    // events(h) -> [ended node ids]
    native!("events", 1, |rt, args| {
        let c = ctx!(rt, args);
        let events = std::mem::take(&mut lock(&c.graph).events);
        let ids = events.into_iter().map(|GraphEvent::Ended(id)| Value::Number(id as f64)).collect();
        Ok(rt.new_array(ids))
    });
    // scriptTake(h, id) -> [playbackTime, [f32 bytes per channel]] or null
    native!("scriptTake", 2, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let block = match lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            Some(Kind::Script(s)) if !s.ready.is_empty() => Some(s.ready.remove(0)),
            _ => None,
        };
        let Some((t, chans)) = block else { return Ok(Value::Null) };
        let mut list = Vec::new();
        for ch in &chans {
            list.push(to_bytes(rt, ch)?);
        }
        let arr = rt.new_array(list);
        Ok(rt.new_array(vec![Value::Number(t), arr]))
    });
    native!("scriptPut", 3, |rt, args| {
        let c = ctx!(rt, args);
        let id = idx(rt, args, 1);
        let list = args.get(2).map(|v| rt.array_to_vec(v).unwrap_or_default()).unwrap_or_default();
        let chans: Vec<Vec<f32>> = list.iter().map(|v| floats(rt, v)).collect();
        if let Some(Kind::Script(s)) = lock(&c.graph).node_mut(id).map(|n| &mut n.kind) {
            s.output.push_back(chans);
            // Keep a bounded backlog if the script falls behind.
            while s.output.len() > 4 {
                s.output.pop_front();
            }
        }
        Ok(Value::Undefined)
    });
    // decode(arrayBuffer, rate) -> [rate, data handle, [f32 bytes per channel]] or an error string.
    // The ArrayBuffer is detached, as decodeAudioData does.
    native!("decode", 2, |rt, args| {
        let Some(v) = args.first() else { return err("no data") };
        let Some(bytes) = rt.buffer_source_bytes(v) else { return err("not an ArrayBuffer") };
        rt.detach_array_buffer(v);
        let rate = num(rt, args, 1);
        match crate::webaudio::decode::decode(&bytes, rate as u32) {
            Ok(d) => {
                let mut list = Vec::new();
                for ch in &d.channels {
                    list.push(to_bytes(rt, ch)?);
                }
                let data = rt.new_host_object(&Value::Null, Rc::new(Data(Arc::new(AudioData { rate: d.rate as f64, channels: d.channels }))));
                let arr = rt.new_array(list);
                Ok(rt.new_array(vec![Value::Number(d.rate as f64), data, arr]))
            }
            Err(e) => err(&e),
        }
    });
}
