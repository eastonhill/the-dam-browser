// The Web Audio API (Web Audio API 1.1): the interfaces scripts see, their
// argument checks and events. The rendering graph is Rust (webaudio/ and
// webaudio_js.rs, reached through `__webaudio`, which this file removes).
//
// Runs after prelude.js. Every context holds a native handle; nodes and
// parameters are numbers in its graph. A node object the script drops is
// released to the graph (FinalizationRegistry), which frees it once it can
// no longer make or pass on sound. Started source nodes are held until
// they end, so their `ended` event reaches them.
(function webAudio(global, native) {
  'use strict';
  if (!native) return;
  const { Event, EventTarget, DOMException, Promise, Float32Array, Uint8Array, ArrayBuffer, WeakMap, Map, Set } = global;
  const setTimeoutO = global.setTimeout;
  const clearTimeoutO = global.clearTimeout;
  const token = Symbol('internal');
  const ILLEGAL = () => new TypeError('Illegal constructor');
  const FLT_MAX = 3.4028234663852886e38;
  const QUANTUM = 128;
  const slots = new WeakMap();
  const S = (o) => {
    const s = slots.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
  };
  const f32 = Math.fround;
  const later = (f) => setTimeoutO(f, 0);

  // ----- WebIDL conversions ---------------------------------------------------------------
  function toFloat(v, what) {
    const n = +v;
    if (!Number.isFinite(n)) throw new TypeError(`${what}: The provided float value is non-finite.`);
    const r = f32(n);
    if (!Number.isFinite(r)) throw new TypeError(`${what}: The provided float value is outside the range of a float.`);
    return r;
  }
  function toDouble(v, what) {
    const n = +v;
    if (!Number.isFinite(n)) throw new TypeError(`${what}: The provided double value is non-finite.`);
    return n;
  }
  function toULong(v) {
    let n = +v;
    if (!Number.isFinite(n)) return 0;
    n = Math.trunc(n) % 4294967296;
    return n < 0 ? n + 4294967296 : n;
  }
  function toEnum(v, list, what) {
    const s = String(v);
    if (!list.includes(s)) throw new TypeError(`${what}: The provided value '${s}' is not a valid enum value.`);
    return s;
  }
  function dict(o, what) {
    if (o === undefined || o === null) return {};
    if (typeof o !== 'object' && typeof o !== 'function') throw new TypeError(`${what}: The provided value is not of type dictionary.`);
    return o;
  }
  function floatSeq(v, what) {
    if (v === null || (typeof v !== 'object' && typeof v !== 'function') || typeof v[Symbol.iterator] !== 'function') throw new TypeError(`${what}: The provided value cannot be converted to a sequence.`);
    const out = [];
    for (const x of v) out.push(toFloat(x, what));
    return out;
  }
  function doubleSeq(v, what) {
    if (v === null || (typeof v !== 'object' && typeof v !== 'function') || typeof v[Symbol.iterator] !== 'function') throw new TypeError(`${what}: The provided value cannot be converted to a sequence.`);
    const out = [];
    for (const x of v) out.push(toDouble(x, what));
    return out;
  }
  const isF32 = (v) => v instanceof Float32Array;
  const isSharedBuffer = (v) => typeof global.SharedArrayBuffer === 'function' && v && v.buffer instanceof global.SharedArrayBuffer;
  const view = (u8) => new Float32Array(u8.buffer, u8.byteOffset, u8.byteLength / 4);
  const dom = (name, msg) => new DOMException(msg, name);

  // ----- Event handler attributes ----------------------------------------------------------
  const handlers = new WeakMap();
  function defineHandler(proto, type) {
    Object.defineProperty(proto, 'on' + type, {
      get() {
        S(this);
        const m = handlers.get(this);
        return (m && m.get(type)) || null;
      },
      set(f) {
        S(this);
        let m = handlers.get(this);
        if (!m) handlers.set(this, (m = new Map()));
        // EventTarget's dispatch calls `this['on' + type]` itself.
        m.set(type, typeof f === 'function' || (f && typeof f === 'object') ? f : null);
      },
      configurable: true,
      enumerable: true,
    });
  }
  const fire = (target, type) => target.dispatchEvent(new Event(type));

  // ----- Events -----------------------------------------------------------------------------
  class OfflineAudioCompletionEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'OfflineAudioCompletionEvent': 2 arguments required.");
      init = dict(init, 'OfflineAudioCompletionEvent');
      if (!(init.renderedBuffer instanceof AudioBuffer)) throw new TypeError("Failed to construct 'OfflineAudioCompletionEvent': required member renderedBuffer is not an AudioBuffer.");
      super(type, init);
      slots.set(this, { renderedBuffer: init.renderedBuffer });
    }
    get renderedBuffer() { return S(this).renderedBuffer; }
  }
  class AudioProcessingEvent extends Event {
    constructor(type, init) {
      if (arguments.length < 2) throw new TypeError("Failed to construct 'AudioProcessingEvent': 2 arguments required.");
      init = dict(init, 'AudioProcessingEvent');
      const playbackTime = toDouble(init.playbackTime, 'AudioProcessingEvent');
      if (!(init.inputBuffer instanceof AudioBuffer) || !(init.outputBuffer instanceof AudioBuffer)) throw new TypeError("Failed to construct 'AudioProcessingEvent': inputBuffer and outputBuffer must be AudioBuffers.");
      super(type, init);
      slots.set(this, { playbackTime, inputBuffer: init.inputBuffer, outputBuffer: init.outputBuffer });
    }
    get playbackTime() { return S(this).playbackTime; }
    get inputBuffer() { return S(this).inputBuffer; }
    get outputBuffer() { return S(this).outputBuffer; }
  }

  // ----- AudioBuffer --------------------------------------------------------------------------
  function checkBufferArgs(channels, length, rate, what) {
    if (channels < 1 || channels > 32) throw dom('NotSupportedError', `${what}: The number of channels provided (${channels}) is outside the range [1, 32].`);
    if (length < 1) throw dom('NotSupportedError', `${what}: The number of frames provided (${length}) is less than or equal to the minimum bound (0).`);
    if (!(rate >= 3000 && rate <= 768000)) throw dom('NotSupportedError', `${what}: The sample rate provided (${rate}) is outside the range [3000, 768000].`);
  }
  function makeBuffer(channels, length, rate, data) {
    const b = Object.create(AudioBuffer.prototype);
    const arrays = data || Array.from({ length: channels }, () => new Float32Array(length));
    slots.set(b, { rate, length, arrays, handle: null, dirty: true });
    return b;
  }
  class AudioBuffer {
    constructor(options) {
      if (arguments.length < 1) throw new TypeError("Failed to construct 'AudioBuffer': 1 argument required, but only 0 present.");
      options = dict(options, "Failed to construct 'AudioBuffer'");
      if (options.length === undefined) throw new TypeError("Failed to construct 'AudioBuffer': required member length is undefined.");
      const length = toULong(options.length);
      const channels = options.numberOfChannels === undefined ? 1 : toULong(options.numberOfChannels);
      if (options.sampleRate === undefined) throw new TypeError("Failed to construct 'AudioBuffer': required member sampleRate is undefined.");
      const rate = toFloat(options.sampleRate, "Failed to construct 'AudioBuffer'");
      checkBufferArgs(channels, length, rate, "Failed to construct 'AudioBuffer'");
      slots.set(this, { rate, length, arrays: Array.from({ length: channels }, () => new Float32Array(length)), handle: null, dirty: true });
    }
    get sampleRate() { return S(this).rate; }
    get length() { return S(this).length; }
    get duration() { const s = S(this); return s.length / s.rate; }
    get numberOfChannels() { return S(this).arrays.length; }
    getChannelData(channel) {
      const s = S(this);
      if (arguments.length < 1) throw new TypeError("Failed to execute 'getChannelData' on 'AudioBuffer': 1 argument required, but only 0 present.");
      const c = toULong(channel);
      if (c >= s.arrays.length) throw dom('IndexSizeError', `Failed to execute 'getChannelData' on 'AudioBuffer': channel index (${c}) exceeds number of channels (${s.arrays.length})`);
      s.dirty = true;
      return s.arrays[c];
    }
    copyFromChannel(destination, channelNumber, bufferOffset = undefined) {
      const s = S(this);
      if (!isF32(destination) || isSharedBuffer(destination)) throw new TypeError("Failed to execute 'copyFromChannel' on 'AudioBuffer': parameter 1 is not of type 'Float32Array'.");
      const c = toULong(channelNumber);
      const off = bufferOffset === undefined ? 0 : toULong(bufferOffset);
      if (c >= s.arrays.length) throw dom('IndexSizeError', `Failed to execute 'copyFromChannel' on 'AudioBuffer': The channelNumber provided (${c}) is outside the range [0, ${s.arrays.length - 1}].`);
      if (off >= s.length) return;
      const n = Math.min(s.length - off, destination.length);
      destination.set(s.arrays[c].subarray(off, off + n));
    }
    copyToChannel(source, channelNumber, bufferOffset = undefined) {
      const s = S(this);
      if (!isF32(source) || isSharedBuffer(source)) throw new TypeError("Failed to execute 'copyToChannel' on 'AudioBuffer': parameter 1 is not of type 'Float32Array'.");
      const c = toULong(channelNumber);
      const off = bufferOffset === undefined ? 0 : toULong(bufferOffset);
      if (c >= s.arrays.length) throw dom('IndexSizeError', `Failed to execute 'copyToChannel' on 'AudioBuffer': The channelNumber provided (${c}) is outside the range [0, ${s.arrays.length - 1}].`);
      if (off >= s.length) return;
      const n = Math.min(s.length - off, source.length);
      s.arrays[c].set(source.subarray(0, n), off);
      s.dirty = true;
    }
  }
  // The contents as the graph holds them ("acquire the content").
  function acquire(buffer) {
    const s = S(buffer);
    if (s.dirty || !s.handle) {
      // "Acquire the content": a detached channel makes all of it empty.
      const detached = s.length > 0 && s.arrays.some((a) => a.length !== s.length);
      const snap = detached ? s.arrays.map(() => new Float32Array(0)) : s.arrays.map((a) => new Float32Array(a));
      s.handle = native.bufferData(s.rate, snap);
      if (!detached) s.arrays = snap;
      s.dirty = false;
    }
    return s.handle;
  }

  // ----- AudioParam ----------------------------------------------------------------------------
  class AudioParam {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); }
    get value() { const s = S(this); return f32(native.paramValue(s.cs.h, s.id, s.index)); }
    set value(v) {
      const s = S(this);
      v = toFloat(v, "Failed to set the 'value' property on 'AudioParam'");
      if (s.locked && s.locked()) throw dom('InvalidStateError', "Failed to set the 'value' property on 'AudioParam': the parameter cannot be changed.");
      automate(s, 0, v, 0, 0);
    }
    get automationRate() { return S(this).rate; }
    set automationRate(v) {
      const s = S(this);
      v = String(v);
      if (v !== 'a-rate' && v !== 'k-rate') return;
      if (s.fixedRate && v !== s.fixedRate) throw dom('InvalidStateError', `Failed to set the 'automationRate' property on 'AudioParam': automationRate cannot be changed to ${v} for this parameter.`);
      s.rate = v;
      native.paramRate(s.cs.h, s.id, s.index, v === 'a-rate');
    }
    get defaultValue() { return S(this).def; }
    get minValue() { return S(this).min; }
    get maxValue() { return S(this).max; }
    setValueAtTime(value, startTime) {
      const s = S(this);
      const what = "Failed to execute 'setValueAtTime' on 'AudioParam'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      value = toFloat(value, what);
      startTime = toDouble(startTime, what);
      if (startTime < 0) throw new RangeError(`${what}: The start time provided (${startTime}) is less than the minimum bound (0).`);
      checkLocked(s, what);
      automate(s, 1, value, startTime, 0);
      return this;
    }
    linearRampToValueAtTime(value, endTime) {
      const s = S(this);
      const what = "Failed to execute 'linearRampToValueAtTime' on 'AudioParam'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      value = toFloat(value, what);
      endTime = toDouble(endTime, what);
      if (endTime < 0) throw new RangeError(`${what}: The end time provided (${endTime}) is less than the minimum bound (0).`);
      checkLocked(s, what);
      automate(s, 2, value, endTime, 0);
      return this;
    }
    exponentialRampToValueAtTime(value, endTime) {
      const s = S(this);
      const what = "Failed to execute 'exponentialRampToValueAtTime' on 'AudioParam'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      value = toFloat(value, what);
      endTime = toDouble(endTime, what);
      if (value === 0) throw new RangeError(`${what}: The float target value provided (0) should not be in the range (-1.40130e-45, 1.40130e-45).`);
      if (endTime < 0) throw new RangeError(`${what}: The end time provided (${endTime}) is less than the minimum bound (0).`);
      checkLocked(s, what);
      automate(s, 3, value, endTime, 0);
      return this;
    }
    setTargetAtTime(target, startTime, timeConstant) {
      const s = S(this);
      const what = "Failed to execute 'setTargetAtTime' on 'AudioParam'";
      if (arguments.length < 3) throw new TypeError(`${what}: 3 arguments required.`);
      target = toFloat(target, what);
      startTime = toDouble(startTime, what);
      timeConstant = toFloat(timeConstant, what);
      if (startTime < 0) throw new RangeError(`${what}: The start time provided (${startTime}) is less than the minimum bound (0).`);
      if (timeConstant < 0) throw new RangeError(`${what}: The time constant provided (${timeConstant}) is less than the minimum bound (0).`);
      checkLocked(s, what);
      automate(s, 4, target, startTime, timeConstant);
      return this;
    }
    setValueCurveAtTime(values, startTime, duration) {
      const s = S(this);
      const what = "Failed to execute 'setValueCurveAtTime' on 'AudioParam'";
      if (arguments.length < 3) throw new TypeError(`${what}: 3 arguments required.`);
      const curve = floatSeq(values, what);
      startTime = toDouble(startTime, what);
      duration = toDouble(duration, what);
      if (startTime < 0) throw new RangeError(`${what}: The start time provided (${startTime}) is less than the minimum bound (0).`);
      if (duration <= 0) throw new RangeError(`${what}: The duration provided (${duration}) is less than or equal to the minimum bound (0).`);
      if (curve.length < 2) throw dom('InvalidStateError', `${what}: The curve length provided (${curve.length}) is less than the minimum bound (2).`);
      checkLocked(s, what);
      if (native.curve(s.cs.h, s.id, s.index, new Float32Array(curve), startTime, duration) === 'overlap') throw dom('NotSupportedError', `${what}: the curve overlaps other automation events.`);
      return this;
    }
    cancelScheduledValues(cancelTime) {
      const s = S(this);
      const what = "Failed to execute 'cancelScheduledValues' on 'AudioParam'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required.`);
      cancelTime = toDouble(cancelTime, what);
      if (cancelTime < 0) throw new RangeError(`${what}: The cancel time provided (${cancelTime}) is less than the minimum bound (0).`);
      checkLocked(s, what);
      automate(s, 5, cancelTime, 0, 0);
      return this;
    }
    cancelAndHoldAtTime(cancelTime) {
      const s = S(this);
      const what = "Failed to execute 'cancelAndHoldAtTime' on 'AudioParam'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required.`);
      cancelTime = toDouble(cancelTime, what);
      if (cancelTime < 0) throw new RangeError(`${what}: The cancel time provided (${cancelTime}) is less than the minimum bound (0).`);
      checkLocked(s, what);
      automate(s, 6, cancelTime, 0, 0);
      return this;
    }
  }
  function checkLocked(s, what) {
    if (s.locked && s.locked()) throw dom('InvalidStateError', `${what}: the parameter cannot be automated.`);
  }
  function automate(s, op, a, b, c) {
    if (native.automate(s.cs.h, s.id, s.index, op, a, b, c) === 'overlap') throw dom('NotSupportedError', 'The automation event overlaps a setValueCurveAtTime curve.');
  }
  function makeParam(cs, id, index, def, min, max, rate, fixedRate, locked) {
    const p = new AudioParam(token);
    slots.set(p, { cs, id, index, def: f32(def), min: f32(min), max: f32(max), rate, fixedRate, locked });
    if (rate === 'k-rate') native.paramRate(cs.h, id, index, false);
    return p;
  }

  // ----- AudioNode -----------------------------------------------------------------------------
  const registry = new FinalizationRegistry((held) => native.release(held.h, held.id));
  const MODES = ['max', 'clamped-max', 'explicit'];
  const INTERPS = ['speakers', 'discrete'];

  class AudioNode extends EventTarget {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); super(); }
    get context() { return S(this).ctx; }
    get numberOfInputs() { return S(this).nIn; }
    get numberOfOutputs() { return S(this).nOut; }
    get channelCount() { return S(this).count; }
    set channelCount(v) {
      const s = S(this);
      v = toULong(v);
      const what = "Failed to set the 'channelCount' property on 'AudioNode'";
      if (s.checkCount) s.checkCount(v, what);
      if (v === 0 || v > 32) throw dom('NotSupportedError', `${what}: The channel count provided (${v}) is outside the range [1, 32].`);
      s.count = v;
      syncChannels(s);
    }
    get channelCountMode() { return S(this).mode; }
    set channelCountMode(v) {
      const s = S(this);
      v = String(v);
      if (!MODES.includes(v)) return;
      if (s.checkMode) s.checkMode(v, "Failed to set the 'channelCountMode' property on 'AudioNode'");
      s.mode = v;
      syncChannels(s);
    }
    get channelInterpretation() { return S(this).interp; }
    set channelInterpretation(v) {
      const s = S(this);
      v = String(v);
      if (!INTERPS.includes(v)) return;
      if (s.checkInterp) s.checkInterp(v, "Failed to set the 'channelInterpretation' property on 'AudioNode'");
      s.interp = v;
      syncChannels(s);
    }
    connect(destination, output = undefined, input = undefined) {
      const s = S(this);
      const what = "Failed to execute 'connect' on 'AudioNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      output = output === undefined ? 0 : toULong(output);
      if (destination instanceof AudioParam) {
        const p = S(destination);
        if (p.cs !== s.cs) throw dom('InvalidAccessError', `${what}: cannot connect to an AudioParam belonging to a different audio context.`);
        if (output >= s.nOut) throw dom('IndexSizeError', `${what}: output index (${output}) exceeds number of outputs (${s.nOut}).`);
        if (p.locked && p.locked()) throw dom('InvalidStateError', `${what}: the parameter cannot be connected to.`);
        native.connect(s.cs.h, s.id, output, p.id, 0, p.index);
        return undefined;
      }
      if (!(destination instanceof AudioNode)) throw new TypeError(`${what}: parameter 1 is not of type 'AudioNode'.`);
      input = input === undefined ? 0 : toULong(input);
      const d = S(destination);
      if (d.cs !== s.cs) throw dom('InvalidAccessError', `${what}: cannot connect to an AudioNode belonging to a different audio context.`);
      if (output >= s.nOut) throw dom('IndexSizeError', `${what}: output index (${output}) exceeds number of outputs (${s.nOut}).`);
      if (input >= d.nIn) throw dom('IndexSizeError', `${what}: input index (${input}) exceeds number of inputs (${d.nIn}).`);
      native.connect(s.cs.h, s.id, output, d.id, input, -1);
      return destination;
    }
    disconnect(destination = undefined, output = undefined, input = undefined) {
      const s = S(this);
      const what = "Failed to execute 'disconnect' on 'AudioNode'";
      const h = s.cs.h;
      const n = arguments.length;
      if (n === 0) {
        native.disconnect(h, s.id, -1, -1, -1, -1);
        return;
      }
      if (typeof destination === 'number' || (!(destination instanceof AudioNode) && !(destination instanceof AudioParam))) {
        if (destination instanceof Object && n >= 1 && typeof destination !== 'number') throw new TypeError(`${what}: parameter 1 is not of type 'AudioNode'.`);
        const o = toULong(destination);
        if (o >= s.nOut) throw dom('IndexSizeError', `${what}: output index (${o}) exceeds number of outputs (${s.nOut}).`);
        native.disconnect(h, s.id, o, -1, -1, -1);
        return;
      }
      const isParam = destination instanceof AudioParam;
      const d = S(destination);
      let o = -1, i = -1;
      if (n >= 2) {
        o = toULong(output);
        if (o >= s.nOut) throw dom('IndexSizeError', `${what}: output index (${o}) exceeds number of outputs (${s.nOut}).`);
      }
      if (n >= 3 && !isParam) {
        i = toULong(input);
        if (i >= d.nIn) throw dom('IndexSizeError', `${what}: input index (${i}) exceeds number of inputs (${d.nIn}).`);
      }
      if (d.cs !== s.cs) throw dom('InvalidAccessError', `${what}: the given destination is not connected.`);
      const param = isParam ? d.index : -1;
      if (!native.isConnected(h, s.id, o, d.id, i, param)) throw dom('InvalidAccessError', `${what}: the given destination is not connected.`);
      native.disconnect(h, s.id, o, d.id, i, isParam ? d.index : -1);
    }
  }
  function syncChannels(s) {
    native.channels(s.cs.h, s.id, s.count, s.mode, s.interp);
  }
  // Set up a node object: its graph node, slot, and the AudioNodeOptions.
  function initNode(node, context, kind, n, opts, cfg) {
    if (!(context instanceof BaseAudioContext)) throw new TypeError(`Failed to construct '${node.constructor.name}': parameter 1 is not of type 'BaseAudioContext'.`);
    const cs = S(context);
    const id = cfg.id !== undefined ? cfg.id : native.node(cs.h, kind, n);
    const s = { ctx: context, cs, id, nIn: cfg.nIn, nOut: cfg.nOut, count: cfg.count, mode: cfg.mode, interp: cfg.interp, checkCount: cfg.checkCount, checkMode: cfg.checkMode, checkInterp: cfg.checkInterp };
    slots.set(node, s);
    if (id !== 0) registry.register(node, { h: cs.h, id });
    syncChannels(s);
    if (opts) initOptions(node, s, opts, `Failed to construct '${node.constructor.name}'`);
    return s;
  }
  const basic = { nIn: 1, nOut: 1, count: 2, mode: 'max', interp: 'speakers' };
  const source = { nIn: 0, nOut: 1, count: 2, mode: 'max', interp: 'speakers' };
  // Set a parameter from an options member, if present.
  function optParam(param, opts, name, what) {
    if (opts[name] !== undefined) {
      const v = toFloat(opts[name], what);
      automate(S(param), 0, v, 0, 0);
    }
  }

  // ----- Scheduled sources -------------------------------------------------------------------
  class AudioScheduledSourceNode extends AudioNode {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); super(token); }
    start(when = undefined) {
      const s = S(this);
      const what = "Failed to execute 'start' on 'AudioScheduledSourceNode'";
      when = when === undefined ? 0 : toDouble(when, what);
      if (s.started) throw dom('InvalidStateError', `${what}: cannot call start more than once.`);
      if (when < 0) throw new RangeError(`${what}: The start time provided (${when}) is less than the minimum bound (0).`);
      s.started = true;
      native.schedule(s.cs.h, s.id, 0, when);
      activate(s, this);
    }
    stop(when = undefined) {
      const s = S(this);
      const what = "Failed to execute 'stop' on 'AudioScheduledSourceNode'";
      when = when === undefined ? 0 : toDouble(when, what);
      if (!s.started) throw dom('InvalidStateError', `${what}: cannot call stop without calling start first.`);
      if (when < 0) throw new RangeError(`${what}: The stop time provided (${when}) is less than the minimum bound (0).`);
      native.schedule(s.cs.h, s.id, 1, when);
    }
  }
  defineHandler(AudioScheduledSourceNode.prototype, 'ended');
  // A started source is held until its `ended` has been fired.
  function activate(s, node) {
    s.cs.active.set(s.id, node);
    schedulePoll(s.cs);
  }

  class OscillatorNode extends AudioScheduledSourceNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'OscillatorNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'Oscillator', 0, opts, source);
      const nyq = s.cs.rate / 2;
      s.frequency = makeParam(s.cs, s.id, 0, 440, -nyq, nyq, 'a-rate');
      s.detune = makeParam(s.cs, s.id, 1, 0, -153600, 153600, 'a-rate');
      s.type = 'sine';
      let type = opts.type === undefined ? 'sine' : toEnum(opts.type, ['sine', 'square', 'sawtooth', 'triangle', 'custom'], what);
      optParam(s.frequency, opts, 'frequency', what);
      optParam(s.detune, opts, 'detune', what);
      if (opts.periodicWave !== undefined) {
        if (!(opts.periodicWave instanceof PeriodicWave)) throw new TypeError(`${what}: member periodicWave is not of type 'PeriodicWave'.`);
        this.setPeriodicWave(opts.periodicWave);
      } else if (type === 'custom') {
        throw dom('InvalidStateError', `${what}: A PeriodicWave must be specified if the type is set to "custom"`);
      } else {
        this.type = type;
      }
    }
    get type() { return S(this).type; }
    set type(v) {
      const s = S(this);
      v = String(v);
      if (!['sine', 'square', 'sawtooth', 'triangle', 'custom'].includes(v)) return;
      if (v === 'custom') {
        if (s.type !== 'custom') throw dom('InvalidStateError', "Failed to set the 'type' property on 'OscillatorNode': 'type' cannot be set directly to 'custom'.  Use setPeriodicWave() to create a custom Oscillator type.");
        return;
      }
      s.type = v;
      native.oscType(s.cs.h, s.id, v);
    }
    get frequency() { return S(this).frequency; }
    get detune() { return S(this).detune; }
    setPeriodicWave(periodicWave) {
      const s = S(this);
      if (!(periodicWave instanceof PeriodicWave)) throw new TypeError("Failed to execute 'setPeriodicWave' on 'OscillatorNode': parameter 1 is not of type 'PeriodicWave'.");
      s.type = 'custom';
      native.oscType(s.cs.h, s.id, S(periodicWave).handle);
    }
  }

  class ConstantSourceNode extends AudioScheduledSourceNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'ConstantSourceNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'ConstantSource', 0, opts, source);
      s.offset = makeParam(s.cs, s.id, 0, 1, -FLT_MAX, FLT_MAX, 'a-rate');
      optParam(s.offset, opts, 'offset', what);
    }
    get offset() { return S(this).offset; }
  }

  class AudioBufferSourceNode extends AudioScheduledSourceNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'AudioBufferSourceNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'AudioBufferSource', 0, opts, source);
      s.playbackRate = makeParam(s.cs, s.id, 0, 1, -FLT_MAX, FLT_MAX, 'k-rate', 'k-rate');
      s.detune = makeParam(s.cs, s.id, 1, 0, -FLT_MAX, FLT_MAX, 'k-rate', 'k-rate');
      s.buffer = null;
      s.bufferSet = false;
      s.loop = false;
      s.loopStart = 0;
      s.loopEnd = 0;
      if (opts.buffer !== undefined && opts.buffer !== null) this.buffer = opts.buffer;
      optParam(s.detune, opts, 'detune', what);
      if (opts.loop !== undefined) s.loop = !!opts.loop;
      if (opts.loopEnd !== undefined) s.loopEnd = toDouble(opts.loopEnd, what);
      if (opts.loopStart !== undefined) s.loopStart = toDouble(opts.loopStart, what);
      optParam(s.playbackRate, opts, 'playbackRate', what);
      syncLoop(s);
    }
    get buffer() { return S(this).buffer; }
    set buffer(b) {
      const s = S(this);
      if (b !== null && !(b instanceof AudioBuffer)) throw new TypeError("Failed to set the 'buffer' property on 'AudioBufferSourceNode': The provided value is not of type 'AudioBuffer'.");
      if (b !== null) {
        if (s.bufferSet) throw dom('InvalidStateError', "Failed to set the 'buffer' property on 'AudioBufferSourceNode': Cannot set buffer to non-null after it has been already been set to a non-null buffer");
        s.bufferSet = true;
      }
      s.buffer = b;
      native.setBuffer(s.cs.h, s.id, b ? acquire(b) : null);
    }
    get playbackRate() { return S(this).playbackRate; }
    get detune() { return S(this).detune; }
    get loop() { return S(this).loop; }
    set loop(v) { const s = S(this); s.loop = !!v; syncLoop(s); }
    get loopStart() { return S(this).loopStart; }
    set loopStart(v) { const s = S(this); s.loopStart = toDouble(v, "Failed to set the 'loopStart' property on 'AudioBufferSourceNode'"); syncLoop(s); }
    get loopEnd() { return S(this).loopEnd; }
    set loopEnd(v) { const s = S(this); s.loopEnd = toDouble(v, "Failed to set the 'loopEnd' property on 'AudioBufferSourceNode'"); syncLoop(s); }
    start(when = undefined, offset = undefined, duration = undefined) {
      const s = S(this);
      const what = "Failed to execute 'start' on 'AudioBufferSourceNode'";
      when = when === undefined ? 0 : toDouble(when, what);
      offset = offset === undefined ? 0 : toDouble(offset, what);
      const hasDuration = duration !== undefined;
      if (hasDuration) duration = toDouble(duration, what);
      if (s.started) throw dom('InvalidStateError', `${what}: cannot call start more than once.`);
      if (when < 0) throw new RangeError(`${what}: The start time provided (${when}) is less than the minimum bound (0).`);
      if (offset < 0) throw new RangeError(`${what}: The offset provided (${offset}) is less than the minimum bound (0).`);
      if (hasDuration && duration < 0) throw new RangeError(`${what}: The duration provided (${duration}) is less than the minimum bound (0).`);
      s.started = true;
      // Re-acquire the buffer's contents as they are now.
      if (s.buffer) native.setBuffer(s.cs.h, s.id, acquire(s.buffer));
      native.sourceStart(s.cs.h, s.id, when, offset, hasDuration ? duration : NaN);
      activate(s, this);
    }
  }
  function syncLoop(s) {
    native.sourceLoop(s.cs.h, s.id, s.loop, s.loopStart, s.loopEnd);
  }

  // ----- Processing nodes ------------------------------------------------------------------------
  class GainNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'GainNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'Gain', 0, opts, basic);
      s.gain = makeParam(s.cs, s.id, 0, 1, -FLT_MAX, FLT_MAX, 'a-rate');
      optParam(s.gain, opts, 'gain', what);
    }
    get gain() { return S(this).gain; }
  }

  class DelayNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'DelayNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      if (!(context instanceof BaseAudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'BaseAudioContext'.`);
      const opts = dict(options, what);
      const max = opts.maxDelayTime === undefined ? 1 : toDouble(opts.maxDelayTime, what);
      if (!(max > 0 && max < 180)) throw dom('NotSupportedError', `${what}: The max delay time provided (${max}) is outside the range (0, 180).`);
      const rate = S(context).rate;
      const s = initNode(this, context, 'Delay', Math.ceil(max * rate), opts, basic);
      s.delayTime = makeParam(s.cs, s.id, 0, 0, 0, max, 'a-rate');
      optParam(s.delayTime, opts, 'delayTime', what);
    }
    get delayTime() { return S(this).delayTime; }
  }

  const BIQUAD_TYPES = ['lowpass', 'highpass', 'bandpass', 'lowshelf', 'highshelf', 'peaking', 'notch', 'allpass'];
  function frequencyResponse(s, frequencyHz, magResponse, phaseResponse, what) {
    if (!isF32(frequencyHz) || !isF32(magResponse) || !isF32(phaseResponse)) throw new TypeError(`${what}: parameters must be Float32Arrays.`);
    if (magResponse.length < frequencyHz.length || phaseResponse.length < frequencyHz.length) throw dom('InvalidAccessError', `${what}: magResponse and phaseResponse must be at least as long as frequencyHz.`);
    const r = native.response(s.cs.h, s.id, frequencyHz);
    magResponse.set(view(r[0]));
    phaseResponse.set(view(r[1]));
  }
  class BiquadFilterNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'BiquadFilterNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'BiquadFilter', 0, opts, basic);
      const nyq = s.cs.rate / 2;
      s.frequency = makeParam(s.cs, s.id, 0, 350, 0, nyq, 'a-rate');
      s.detune = makeParam(s.cs, s.id, 1, 0, -1200 * Math.log2(FLT_MAX), 1200 * Math.log2(FLT_MAX), 'a-rate');
      s.Q = makeParam(s.cs, s.id, 2, 1, -FLT_MAX, FLT_MAX, 'a-rate');
      s.gain = makeParam(s.cs, s.id, 3, 0, -FLT_MAX, Math.fround(40 * Math.fround(Math.log10(FLT_MAX))), 'a-rate');
      s.type = 'lowpass';
      if (opts.Q !== undefined) optParam(s.Q, opts, 'Q', what);
      optParam(s.detune, opts, 'detune', what);
      optParam(s.frequency, opts, 'frequency', what);
      optParam(s.gain, opts, 'gain', what);
      if (opts.type !== undefined) this.type = toEnum(opts.type, BIQUAD_TYPES, what);
    }
    get type() { return S(this).type; }
    set type(v) {
      const s = S(this);
      v = String(v);
      if (!BIQUAD_TYPES.includes(v)) return;
      s.type = v;
      native.biquadType(s.cs.h, s.id, v);
    }
    get frequency() { return S(this).frequency; }
    get detune() { return S(this).detune; }
    get Q() { return S(this).Q; }
    get gain() { return S(this).gain; }
    getFrequencyResponse(frequencyHz, magResponse, phaseResponse) {
      if (arguments.length < 3) throw new TypeError("Failed to execute 'getFrequencyResponse' on 'BiquadFilterNode': 3 arguments required.");
      frequencyResponse(S(this), frequencyHz, magResponse, phaseResponse, "Failed to execute 'getFrequencyResponse' on 'BiquadFilterNode'");
    }
  }

  class IIRFilterNode extends AudioNode {
    constructor(context, options) {
      super(token);
      const what = "Failed to construct 'IIRFilterNode'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      if (!(context instanceof BaseAudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'BaseAudioContext'.`);
      const opts = dict(options, what);
      if (opts.feedback === undefined) throw new TypeError(`${what}: required member feedback is undefined.`);
      if (opts.feedforward === undefined) throw new TypeError(`${what}: required member feedforward is undefined.`);
      const feedback = doubleSeq(opts.feedback, what);
      const feedforward = doubleSeq(opts.feedforward, what);
      if (feedforward.length === 0 || feedforward.length > 20) throw dom('NotSupportedError', `${what}: The feedforward array length provided (${feedforward.length}) is outside the range [1, 20].`);
      if (feedback.length === 0 || feedback.length > 20) throw dom('NotSupportedError', `${what}: The feedback array length provided (${feedback.length}) is outside the range [1, 20].`);
      if (feedforward.every((x) => x === 0)) throw dom('InvalidStateError', `${what}: At least one feedforward coefficient must be non-zero.`);
      if (feedback[0] === 0) throw dom('InvalidStateError', `${what}: First feedback coefficient cannot be zero.`);
      const cs = S(context);
      const id = native.iir(cs.h, feedforward, feedback);
      initNode(this, context, 'IIRFilter', 0, opts, Object.assign({ id }, basic));
    }
    getFrequencyResponse(frequencyHz, magResponse, phaseResponse) {
      if (arguments.length < 3) throw new TypeError("Failed to execute 'getFrequencyResponse' on 'IIRFilterNode': 3 arguments required.");
      frequencyResponse(S(this), frequencyHz, magResponse, phaseResponse, "Failed to execute 'getFrequencyResponse' on 'IIRFilterNode'");
    }
  }

  class DynamicsCompressorNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'DynamicsCompressorNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const cfg = Object.assign({}, basic, {
        mode: 'clamped-max',
        checkCount: (v, w) => { if (v > 2) throw dom('NotSupportedError', `${w}: The channel count provided (${v}) is outside the range [1, 2].`); },
        checkMode: (v, w) => { if (v === 'max') throw dom('NotSupportedError', `${w}: The provided value 'max' is not an allowed value for ChannelCountMode.`); },
      });
      const s = initNode(this, context, 'DynamicsCompressor', 0, opts, cfg);
      s.auto = true;
      const locked = () => s.auto;
      s.threshold = makeParam(s.cs, s.id, 0, -24, -100, 0, 'k-rate', 'k-rate');
      s.knee = makeParam(s.cs, s.id, 1, 30, 0, 40, 'k-rate', 'k-rate');
      s.ratio = makeParam(s.cs, s.id, 2, 12, 1, 20, 'k-rate', 'k-rate');
      s.attack = makeParam(s.cs, s.id, 3, 0.003, 0, 1, 'k-rate', 'k-rate');
      s.release = makeParam(s.cs, s.id, 4, 0.25, 0, 1, 'k-rate', 'k-rate');
      s.makeupGain = makeParam(s.cs, s.id, 5, 0, -FLT_MAX, Math.fround(20 * Math.fround(Math.log10(FLT_MAX))), 'k-rate', 'k-rate', locked);
      optParam(s.attack, opts, 'attack', what);
      optParam(s.knee, opts, 'knee', what);
      if (opts.makeupGain !== undefined && opts.makeupGain !== 'automatic') {
        const v = toFloat(opts.makeupGain, what);
        s.auto = false;
        native.compressorMakeup(s.cs.h, s.id, false);
        automate(S(s.makeupGain), 0, v, 0, 0);
      }
      optParam(s.ratio, opts, 'ratio', what);
      optParam(s.release, opts, 'release', what);
      optParam(s.threshold, opts, 'threshold', what);
    }
    get threshold() { return S(this).threshold; }
    get knee() { return S(this).knee; }
    get ratio() { return S(this).ratio; }
    get reduction() { const s = S(this); return f32(native.reduction(s.cs.h, s.id)); }
    get attack() { return S(this).attack; }
    get release() { return S(this).release; }
    get makeupGain() { return S(this).makeupGain; }
  }

  class AnalyserNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'AnalyserNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'Analyser', 0, opts, basic);
      s.fftSize = 2048;
      s.minDb = -100;
      s.maxDb = -30;
      s.smoothing = 0.8;
      if (opts.fftSize !== undefined) this.fftSize = opts.fftSize;
      const max = opts.maxDecibels === undefined ? -30 : toDouble(opts.maxDecibels, what);
      const min = opts.minDecibels === undefined ? -100 : toDouble(opts.minDecibels, what);
      if (min >= max) throw dom('IndexSizeError', `${what}: The minDecibels value (${min}) must be less than maxDecibels (${max}).`);
      s.minDb = min;
      s.maxDb = max;
      if (opts.smoothingTimeConstant !== undefined) this.smoothingTimeConstant = opts.smoothingTimeConstant;
      syncAnalyser(s);
    }
    get fftSize() { return S(this).fftSize; }
    set fftSize(v) {
      const s = S(this);
      v = toULong(v);
      if (v < 32 || v > 32768 || (v & (v - 1)) !== 0) throw dom('IndexSizeError', `Failed to set the 'fftSize' property on 'AnalyserNode': The value provided (${v}) is not a power of two in the range [32, 32768].`);
      s.fftSize = v;
      syncAnalyser(s);
    }
    get frequencyBinCount() { return S(this).fftSize / 2; }
    get minDecibels() { return S(this).minDb; }
    set minDecibels(v) {
      const s = S(this);
      v = toDouble(v, "Failed to set the 'minDecibels' property on 'AnalyserNode'");
      if (v >= s.maxDb) throw dom('IndexSizeError', `Failed to set the 'minDecibels' property on 'AnalyserNode': The minDecibels provided (${v}) is greater than or equal to the maximum bound (${s.maxDb}).`);
      s.minDb = v;
      syncAnalyser(s);
    }
    get maxDecibels() { return S(this).maxDb; }
    set maxDecibels(v) {
      const s = S(this);
      v = toDouble(v, "Failed to set the 'maxDecibels' property on 'AnalyserNode'");
      if (v <= s.minDb) throw dom('IndexSizeError', `Failed to set the 'maxDecibels' property on 'AnalyserNode': The maxDecibels provided (${v}) is less than or equal to the minimum bound (${s.minDb}).`);
      s.maxDb = v;
      syncAnalyser(s);
    }
    get smoothingTimeConstant() { return S(this).smoothing; }
    set smoothingTimeConstant(v) {
      const s = S(this);
      v = toDouble(v, "Failed to set the 'smoothingTimeConstant' property on 'AnalyserNode'");
      if (v < 0 || v > 1) throw dom('IndexSizeError', `Failed to set the 'smoothingTimeConstant' property on 'AnalyserNode': The smoothing value provided (${v}) is outside the range [0, 1].`);
      s.smoothing = v;
      syncAnalyser(s);
    }
    getFloatFrequencyData(array) {
      const s = S(this);
      if (!isF32(array)) throw new TypeError("Failed to execute 'getFloatFrequencyData' on 'AnalyserNode': parameter 1 is not of type 'Float32Array'.");
      const d = view(native.analyserData(s.cs.h, s.id, true));
      array.set(d.subarray(0, Math.min(array.length, d.length)));
    }
    getByteFrequencyData(array) {
      const s = S(this);
      if (!(array instanceof Uint8Array)) throw new TypeError("Failed to execute 'getByteFrequencyData' on 'AnalyserNode': parameter 1 is not of type 'Uint8Array'.");
      const d = view(native.analyserData(s.cs.h, s.id, true));
      const n = Math.min(array.length, d.length);
      const scale = 255 / (s.maxDb - s.minDb);
      for (let i = 0; i < n; i++) {
        const b = Math.floor(scale * (d[i] - s.minDb));
        array[i] = b < 0 ? 0 : b > 255 ? 255 : b;
      }
    }
    getFloatTimeDomainData(array) {
      const s = S(this);
      if (!isF32(array)) throw new TypeError("Failed to execute 'getFloatTimeDomainData' on 'AnalyserNode': parameter 1 is not of type 'Float32Array'.");
      const d = view(native.analyserData(s.cs.h, s.id, false));
      array.set(d.subarray(0, Math.min(array.length, d.length)));
    }
    getByteTimeDomainData(array) {
      const s = S(this);
      if (!(array instanceof Uint8Array)) throw new TypeError("Failed to execute 'getByteTimeDomainData' on 'AnalyserNode': parameter 1 is not of type 'Uint8Array'.");
      const d = view(native.analyserData(s.cs.h, s.id, false));
      const n = Math.min(array.length, d.length);
      for (let i = 0; i < n; i++) {
        const b = Math.floor(128 * (1 + d[i]));
        array[i] = b < 0 ? 0 : b > 255 ? 255 : b;
      }
    }
  }
  function syncAnalyser(s) {
    native.analyser(s.cs.h, s.id, s.fftSize, s.minDb, s.maxDb, s.smoothing);
  }

  class ChannelSplitterNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'ChannelSplitterNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      if (!(context instanceof BaseAudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'BaseAudioContext'.`);
      const opts = dict(options, what);
      const n = opts.numberOfOutputs === undefined ? 6 : toULong(opts.numberOfOutputs);
      if (n < 1 || n > 32) throw dom('IndexSizeError', `${what}: The number of outputs provided (${n}) is outside the range [1, 32].`);
      initNode(this, context, 'ChannelSplitter', n, opts, {
        nIn: 1, nOut: n, count: n, mode: 'explicit', interp: 'discrete',
        checkCount: (v, w) => { if (v !== n) throw dom('InvalidStateError', `${w}: channelCount cannot be changed from ${n} to ${v}`); },
        checkMode: (v, w) => { if (v !== 'explicit') throw dom('InvalidStateError', `${w}: channelCountMode cannot be changed from 'explicit' to '${v}'`); },
        checkInterp: (v, w) => { if (v !== 'discrete') throw dom('InvalidStateError', `${w}: channelInterpretation cannot be changed from 'discrete' to '${v}'`); },
      });
    }
  }

  class ChannelMergerNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'ChannelMergerNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      if (!(context instanceof BaseAudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'BaseAudioContext'.`);
      const opts = dict(options, what);
      const n = opts.numberOfInputs === undefined ? 6 : toULong(opts.numberOfInputs);
      if (n < 1 || n > 32) throw dom('IndexSizeError', `${what}: The number of inputs provided (${n}) is outside the range [1, 32].`);
      initNode(this, context, 'ChannelMerger', n, opts, {
        nIn: n, nOut: 1, count: 1, mode: 'explicit', interp: 'speakers',
        checkCount: (v, w) => { if (v !== 1) throw dom('InvalidStateError', `${w}: channelCount cannot be changed from 1 to ${v}`); },
        checkMode: (v, w) => { if (v !== 'explicit') throw dom('InvalidStateError', `${w}: channelCountMode cannot be changed from 'explicit' to '${v}'`); },
      });
    }
  }

  class StereoPannerNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'StereoPannerNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'StereoPanner', 0, opts, Object.assign({}, basic, {
        mode: 'clamped-max',
        checkCount: (v, w) => { if (v > 2) throw dom('NotSupportedError', `${w}: The channel count provided (${v}) is outside the range [1, 2].`); },
        checkMode: (v, w) => { if (v === 'max') throw dom('NotSupportedError', `${w}: Panner: 'max' is not allowed`); },
      }));
      s.pan = makeParam(s.cs, s.id, 0, 0, -1, 1, 'a-rate');
      optParam(s.pan, opts, 'pan', what);
    }
    get pan() { return S(this).pan; }
  }

  class WaveShaperNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'WaveShaperNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'WaveShaper', 0, opts, basic);
      s.curve = null;
      s.oversample = 'none';
      if (opts.curve !== undefined && opts.curve !== null) {
        const c = floatSeq(opts.curve, what);
        if (c.length < 2) throw dom('InvalidStateError', `${what}: The curve length provided (${c.length}) is less than the minimum bound (2).`);
        this.curve = new Float32Array(c);
      }
      if (opts.oversample !== undefined) s.oversample = toEnum(opts.oversample, ['none', '2x', '4x'], what);
    }
    get curve() { return S(this).curve; }
    set curve(v) {
      const s = S(this);
      const what = "Failed to set the 'curve' property on 'WaveShaperNode'";
      if (v !== null && !isF32(v)) throw new TypeError(`${what}: The provided value is not of type 'Float32Array'.`);
      if (v !== null && v.length < 2) throw dom('InvalidStateError', `${what}: The curve length provided (${v.length}) is less than the minimum bound (2).`);
      // The node keeps its own copy; the attribute returns the array given.
      s.curve = v;
      native.shaperCurve(s.cs.h, s.id, v === null ? null : new Float32Array(v));
    }
    get oversample() { return S(this).oversample; }
    set oversample(v) {
      const s = S(this);
      v = String(v);
      if (['none', '2x', '4x'].includes(v)) s.oversample = v;
    }
  }

  const stereoOnly = (name) => ({
    checkCount: (v, w) => { if (v > 2) throw dom('NotSupportedError', `${w}: The channel count provided (${v}) is outside the range [1, 2].`); },
    checkMode: (v, w) => { if (v === 'max') throw dom('NotSupportedError', `${w}: ${name}: 'max' is not allowed`); },
  });

  class ConvolverNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'ConvolverNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'Convolver', 0, null, Object.assign({}, basic, { mode: 'clamped-max' }, stereoOnly('Convolver')));
      s.buffer = null;
      s.normalize = !opts.disableNormalization;
      if (opts.buffer !== undefined && opts.buffer !== null) this.buffer = opts.buffer;
      initOptions(this, s, opts, what);
    }
    get buffer() { return S(this).buffer; }
    set buffer(b) {
      const s = S(this);
      const what = "Failed to set the 'buffer' property on 'ConvolverNode'";
      if (b !== null && !(b instanceof AudioBuffer)) throw new TypeError(`${what}: The provided value is not of type 'AudioBuffer'.`);
      if (b !== null) {
        const bs = S(b);
        const n = bs.arrays.length;
        if (n !== 1 && n !== 2 && n !== 4) throw dom('NotSupportedError', `${what}: The buffer must have 1, 2, or 4 channels, not ${n}`);
        if (bs.rate !== s.cs.rate) throw dom('NotSupportedError', `${what}: The buffer sample rate ${bs.rate} does not match the context rate ${s.cs.rate}`);
      }
      s.buffer = b;
      native.convolverBuffer(s.cs.h, s.id, b ? acquire(b) : null, s.normalize);
    }
    get normalize() { return S(this).normalize; }
    set normalize(v) { S(this).normalize = !!v; }
  }

  const PANNING = ['equalpower', 'HRTF'];
  const DISTANCE = ['linear', 'inverse', 'exponential'];
  class PannerNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'PannerNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      const opts = dict(options, what);
      const s = initNode(this, context, 'Panner', 0, null, Object.assign({}, basic, { mode: 'clamped-max' }, stereoOnly('Panner')));
      const names = ['positionX', 'positionY', 'positionZ', 'orientationX', 'orientationY', 'orientationZ'];
      const defs = [0, 0, 0, 1, 0, 0];
      s.params = names.map((n, i) => makeParam(s.cs, s.id, i, defs[i], -FLT_MAX, FLT_MAX, 'a-rate'));
      Object.assign(s, { panningModel: 'equalpower', distanceModel: 'inverse', refDistance: 1, maxDistance: 10000, rolloffFactor: 1, coneInnerAngle: 360, coneOuterAngle: 360, coneOuterGain: 0 });
      initOptions(this, s, opts, what);
      if (opts.panningModel !== undefined) s.panningModel = toEnum(opts.panningModel, PANNING, what);
      if (opts.distanceModel !== undefined) s.distanceModel = toEnum(opts.distanceModel, DISTANCE, what);
      names.forEach((n, i) => optParam(s.params[i], opts, n, what));
      for (const key of ['refDistance', 'maxDistance', 'rolloffFactor', 'coneInnerAngle', 'coneOuterAngle', 'coneOuterGain']) {
        if (opts[key] !== undefined) this[key] = opts[key];
      }
      syncPanner(s);
    }
    get panningModel() { return S(this).panningModel; }
    set panningModel(v) { const s = S(this); v = String(v); if (PANNING.includes(v)) { s.panningModel = v; syncPanner(s); } }
    get positionX() { return S(this).params[0]; }
    get positionY() { return S(this).params[1]; }
    get positionZ() { return S(this).params[2]; }
    get orientationX() { return S(this).params[3]; }
    get orientationY() { return S(this).params[4]; }
    get orientationZ() { return S(this).params[5]; }
    get distanceModel() { return S(this).distanceModel; }
    set distanceModel(v) { const s = S(this); v = String(v); if (DISTANCE.includes(v)) { s.distanceModel = v; syncPanner(s); } }
    get refDistance() { return S(this).refDistance; }
    set refDistance(v) {
      const s = S(this);
      v = toDouble(v, "Failed to set the 'refDistance' property on 'PannerNode'");
      if (v < 0) throw new RangeError(`Failed to set the 'refDistance' property on 'PannerNode': The refDistance provided (${v}) is less than the minimum bound (0).`);
      s.refDistance = v;
      syncPanner(s);
    }
    get maxDistance() { return S(this).maxDistance; }
    set maxDistance(v) {
      const s = S(this);
      v = toDouble(v, "Failed to set the 'maxDistance' property on 'PannerNode'");
      if (v <= 0) throw new RangeError(`Failed to set the 'maxDistance' property on 'PannerNode': The maxDistance provided (${v}) is less than or equal to the minimum bound (0).`);
      s.maxDistance = v;
      syncPanner(s);
    }
    get rolloffFactor() { return S(this).rolloffFactor; }
    set rolloffFactor(v) {
      const s = S(this);
      v = toDouble(v, "Failed to set the 'rolloffFactor' property on 'PannerNode'");
      if (v < 0) throw new RangeError(`Failed to set the 'rolloffFactor' property on 'PannerNode': The rolloffFactor provided (${v}) is less than the minimum bound (0).`);
      s.rolloffFactor = v;
      syncPanner(s);
    }
    get coneInnerAngle() { return S(this).coneInnerAngle; }
    set coneInnerAngle(v) { const s = S(this); s.coneInnerAngle = toDouble(v, "Failed to set the 'coneInnerAngle' property on 'PannerNode'"); syncPanner(s); }
    get coneOuterAngle() { return S(this).coneOuterAngle; }
    set coneOuterAngle(v) { const s = S(this); s.coneOuterAngle = toDouble(v, "Failed to set the 'coneOuterAngle' property on 'PannerNode'"); syncPanner(s); }
    get coneOuterGain() { return S(this).coneOuterGain; }
    set coneOuterGain(v) {
      const s = S(this);
      v = toDouble(v, "Failed to set the 'coneOuterGain' property on 'PannerNode'");
      if (v < 0 || v > 1) throw dom('InvalidStateError', `Failed to set the 'coneOuterGain' property on 'PannerNode': The coneOuterGain provided (${v}) is outside the range [0, 1].`);
      s.coneOuterGain = v;
      syncPanner(s);
    }
    setPosition(x, y, z) {
      const s = S(this);
      const what = "Failed to execute 'setPosition' on 'PannerNode'";
      if (arguments.length < 3) throw new TypeError(`${what}: 3 arguments required.`);
      [x, y, z].map((v) => toFloat(v, what)).forEach((v, i) => { s.params[i].value = v; });
    }
    setOrientation(x, y, z) {
      const s = S(this);
      const what = "Failed to execute 'setOrientation' on 'PannerNode'";
      if (arguments.length < 3) throw new TypeError(`${what}: 3 arguments required.`);
      [x, y, z].map((v) => toFloat(v, what)).forEach((v, i) => { s.params[i + 3].value = v; });
    }
  }
  function syncPanner(s) {
    native.panner(s.cs.h, s.id, s.panningModel === 'HRTF', s.distanceModel, s.refDistance, s.maxDistance, s.rolloffFactor, s.coneInnerAngle, s.coneOuterAngle, s.coneOuterGain);
  }
  // The AudioNodeOptions members, for nodes that set them after their own.
  function initOptions(node, s, opts, what) {
    if (opts.channelCount !== undefined) {
      const v = toULong(opts.channelCount);
      if (s.checkCount) s.checkCount(v, what);
      if (v === 0 || v > 32) throw dom('NotSupportedError', `${what}: The channel count provided (${v}) is outside the range [1, 32].`);
      s.count = v;
    }
    if (opts.channelCountMode !== undefined) {
      const v = toEnum(opts.channelCountMode, MODES, what);
      if (s.checkMode) s.checkMode(v, what);
      s.mode = v;
    }
    if (opts.channelInterpretation !== undefined) {
      const v = toEnum(opts.channelInterpretation, INTERPS, what);
      if (s.checkInterp) s.checkInterp(v, what);
      s.interp = v;
    }
    syncChannels(s);
  }

  class ScriptProcessorNode extends AudioNode {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); super(token); }
    get bufferSize() { return S(this).bufferSize; }
  }
  defineHandler(ScriptProcessorNode.prototype, 'audioprocess');

  class MediaElementAudioSourceNode extends AudioNode {
    constructor(context, options) {
      super(token);
      const what = "Failed to construct 'MediaElementAudioSourceNode'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      if (!(context instanceof AudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'AudioContext'.`);
      const opts = dict(options, what);
      const el = opts.mediaElement;
      if (!(el instanceof global.HTMLMediaElement)) throw new TypeError(`${what}: member mediaElement is not of type 'HTMLMediaElement'.`);
      if (usedElements.has(el)) throw dom('InvalidStateError', `${what}: HTMLMediaElement already connected previously to a different MediaElementSourceNode.`);
      usedElements.add(el);
      const s = initNode(this, context, 'MediaElementAudioSource', 0, null, source);
      s.mediaElement = el;
    }
    get mediaElement() { return S(this).mediaElement; }
  }
  const usedElements = new WeakSet();

  // MediaStream nodes. There is no MediaStream API (Media Capture) yet: the
  // destination's stream is a small stand-in that is not exposed as a
  // global, and the nodes carry silence.
  class StreamTrack {
    constructor() { this.kind = 'audio'; this.id = randomId(); this.label = ''; this.enabled = true; this.muted = false; this.readyState = 'live'; }
    stop() { this.readyState = 'ended'; }
  }
  class Stream {
    constructor(tracks) { this.id = randomId(); this.active = true; tracks.forEach((t) => streamTracks.set(this, t)); }
    getAudioTracks() { const t = streamTracks.get(this); return t ? [t] : []; }
    getVideoTracks() { return []; }
    getTracks() { return this.getAudioTracks(); }
  }
  const streamTracks = new WeakMap();
  function randomId() {
    const b = new Uint8Array(16);
    global.crypto.getRandomValues(b);
    return Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
  }
  class MediaStreamAudioDestinationNode extends AudioNode {
    constructor(context, options = undefined) {
      super(token);
      const what = "Failed to construct 'MediaStreamAudioDestinationNode'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      if (!(context instanceof AudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'AudioContext'.`);
      const s = initNode(this, context, 'MediaStreamAudioDestination', 0, dict(options, what), { nIn: 1, nOut: 0, count: 2, mode: 'explicit', interp: 'speakers' });
      s.stream = new Stream([new StreamTrack()]);
    }
    get stream() { return S(this).stream; }
  }
  class MediaStreamAudioSourceNode extends AudioNode {
    constructor(context, options) {
      super(token);
      const what = "Failed to construct 'MediaStreamAudioSourceNode'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      if (!(context instanceof AudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'AudioContext'.`);
      const opts = dict(options, what);
      const stream = opts.mediaStream;
      if (!stream || typeof stream.getAudioTracks !== 'function') throw new TypeError(`${what}: member mediaStream is not of type 'MediaStream'.`);
      if (!stream.getAudioTracks().length) throw dom('InvalidStateError', `${what}: MediaStream has no audio track`);
      const s = initNode(this, context, 'MediaStreamAudioSource', 0, null, source);
      s.mediaStream = stream;
    }
    get mediaStream() { return S(this).mediaStream; }
  }
  class MediaStreamTrackAudioSourceNode extends AudioNode {
    constructor(context, options) {
      super(token);
      const what = "Failed to construct 'MediaStreamTrackAudioSourceNode'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      if (!(context instanceof AudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'AudioContext'.`);
      const opts = dict(options, what);
      const track = opts.mediaStreamTrack;
      if (!track || typeof track !== 'object' || track.kind !== 'audio') throw new TypeError(`${what}: member mediaStreamTrack is not an audio MediaStreamTrack.`);
      initNode(this, context, 'MediaStreamAudioSource', 0, null, source);
    }
  }

  class AudioDestinationNode extends AudioNode {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); super(token); }
    get maxChannelCount() { return S(this).maxChannels; }
  }

  class AudioListener {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); }
    get positionX() { return S(this).p[0]; }
    get positionY() { return S(this).p[1]; }
    get positionZ() { return S(this).p[2]; }
    get forwardX() { return S(this).p[3]; }
    get forwardY() { return S(this).p[4]; }
    get forwardZ() { return S(this).p[5]; }
    get upX() { return S(this).p[6]; }
    get upY() { return S(this).p[7]; }
    get upZ() { return S(this).p[8]; }
    setPosition(x, y, z) {
      const p = S(this).p;
      const what = "Failed to execute 'setPosition' on 'AudioListener'";
      [x, y, z].forEach((v, i) => { p[i].value = toFloat(v, what); });
    }
    setOrientation(x, y, z, xUp, yUp, zUp) {
      const p = S(this).p;
      const what = "Failed to execute 'setOrientation' on 'AudioListener'";
      [x, y, z, xUp, yUp, zUp].forEach((v, i) => { p[i + 3].value = toFloat(v, what); });
    }
  }

  class PeriodicWave {
    constructor(context, options = undefined) {
      const what = "Failed to construct 'PeriodicWave'";
      if (arguments.length < 1) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      if (!(context instanceof BaseAudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'BaseAudioContext'.`);
      const opts = dict(options, what);
      const normalize = !opts.disableNormalization;
      let real = opts.real === undefined ? null : floatSeq(opts.real, what);
      let imag = opts.imag === undefined ? null : floatSeq(opts.imag, what);
      if (real && imag) {
        if (real.length !== imag.length) throw dom('IndexSizeError', `${what}: real and imag arrays must have the same length (${real.length} vs ${imag.length}).`);
      }
      if (real && real.length < 2) throw dom('IndexSizeError', `${what}: The length of the real array provided (${real.length}) is less than the minimum bound (2).`);
      if (imag && imag.length < 2) throw dom('IndexSizeError', `${what}: The length of the imag array provided (${imag.length}) is less than the minimum bound (2).`);
      if (!real && !imag) {
        real = [0, 0];
        imag = [0, 1];
      } else if (!real) {
        real = new Array(imag.length).fill(0);
      } else if (!imag) {
        imag = new Array(real.length).fill(0);
      }
      slots.set(this, { handle: native.wave(new Float32Array(real), new Float32Array(imag), normalize) });
    }
  }

  // ----- AudioWorklet -------------------------------------------------------------------------
  class AudioParamMap {
    constructor() {
      if (arguments[0] !== token) throw ILLEGAL();
      slots.set(this, { map: arguments[1] });
    }
    get size() { return S(this).map.size; }
    get(key) { return S(this).map.get(String(key)); }
    has(key) { return S(this).map.has(String(key)); }
    entries() { return S(this).map.entries(); }
    keys() { return S(this).map.keys(); }
    values() { return S(this).map.values(); }
    forEach(cb, thisArg = undefined) {
      for (const [k, v] of S(this).map.entries()) cb.call(thisArg, v, k, this);
    }
    [Symbol.iterator]() { return S(this).map.entries(); }
  }

  function makePortPair() {
    if (typeof global.MessageChannel === 'function') {
      const ch = new global.MessageChannel();
      return [ch.port1, ch.port2];
    }
    // Minimal fallback MessagePort pair if MessageChannel is unavailable.
    const mk = () => {
      const p = new EventTarget();
      defineHandler(p, 'message');
      p._q = [];
      p._started = false;
      p.start = () => {
        if (p._started) return;
        p._started = true;
        const q = p._q;
        p._q = [];
        for (const ev of q) later(() => p.dispatchEvent(ev));
      };
      p.close = () => { p._closed = true; };
      p.postMessage = (data) => {
        if (p._closed || !p._peer || p._peer._closed) return;
        const peer = p._peer;
        const ev = typeof global.MessageEvent === 'function'
          ? new global.MessageEvent('message', { data })
          : Object.assign(new Event('message'), { data });
        if (peer._started || peer.onmessage) later(() => peer.dispatchEvent(ev));
        else peer._q.push(ev);
      };
      return p;
    };
    const p1 = mk(), p2 = mk();
    p1._peer = p2;
    p2._peer = p1;
    return [p1, p2];
  }

  function checkCloneable(v, seen) {
    if (v === undefined || v === null || typeof v !== 'object') return;
    if (typeof global.SharedArrayBuffer === 'function') {
      if (v instanceof global.SharedArrayBuffer || (ArrayBuffer.isView(v) && v.buffer instanceof global.SharedArrayBuffer)) {
        if (!global.crossOriginIsolated) {
          throw dom('DataCloneError', 'SharedArrayBuffer cannot be cloned without cross-origin isolation.');
        }
        return;
      }
    }
    if (seen.has(v)) return;
    seen.add(v);
    if (Array.isArray(v)) {
      for (let i = 0; i < v.length; i++) checkCloneable(v[i], seen);
    } else if (!ArrayBuffer.isView(v) && !(v instanceof ArrayBuffer)) {
      for (const k of Object.keys(v)) checkCloneable(v[k], seen);
    }
  }

  function cloneValue(v) {
    if (v === undefined || v === null || typeof v !== 'object') return v;
    checkCloneable(v, new Set());
    if (typeof global.structuredClone === 'function') {
      try {
        return global.structuredClone(v);
      } catch (e) {
        if (e && e.name === 'DataCloneError') throw e;
      }
    }
    try { return JSON.parse(JSON.stringify(v)); } catch (_) { return v; }
  }

  function initWorkletScope(cs) {
    const [mainPort, scopePort] = makePortPair();
    const aw = {
      cs,
      mainPort,
      scopePort,
      processors: new Map(),
      loadedModules: new Set(),
      loadingModules: new Map(),
      currentModuleUrl: '',
      currentFrame: 0,
      inProcess: false,
      pendingPort: null,
    };

    class AudioWorkletProcessor {
      constructor() {
        const port = aw.pendingPort;
        aw.pendingPort = null;
        if (!port) throw new TypeError("Failed to construct 'AudioWorkletProcessor': AudioWorkletProcessor cannot be constructed directly.");
        Object.defineProperty(this, 'port', { value: port, enumerable: true, configurable: true });
      }
    }

    function registerProcessor(name, processorCtor) {
      const what = "Failed to execute 'registerProcessor' on 'AudioWorkletGlobalScope'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required.`);
      name = String(name);
      if (name.length === 0) throw dom('NotSupportedError', `${what}: Name cannot be empty.`);
      if (aw.processors.has(name)) throw dom('NotSupportedError', `${what}: A processor with name '${name}' is already registered.`);
      if (typeof processorCtor !== 'function' || !processorCtor.prototype || typeof processorCtor.prototype !== 'object') {
        throw new TypeError(`${what}: parameter 2 is not a constructor.`);
      }
      const rawDescs = processorCtor.parameterDescriptors;
      const descriptors = [];
      if (rawDescs !== undefined) {
        if (rawDescs === null || typeof rawDescs[Symbol.iterator] !== 'function') {
          throw new TypeError(`${what}: parameterDescriptors is not iterable.`);
        }
        const seen = new Set();
        for (const item of rawDescs) {
          if (!item || typeof item !== 'object') throw new TypeError(`${what}: parameterDescriptor must be an object.`);
          if (item.name === undefined) throw new TypeError(`${what}: parameterDescriptor requires a 'name'.`);
          const pname = String(item.name);
          if (seen.has(pname)) throw dom('NotSupportedError', `${what}: Duplicate parameter descriptor name '${pname}'.`);
          seen.add(pname);
          const def = item.defaultValue === undefined ? 0 : toFloat(item.defaultValue, what);
          const min = item.minValue === undefined ? -FLT_MAX : toFloat(item.minValue, what);
          const max = item.maxValue === undefined ? FLT_MAX : toFloat(item.maxValue, what);
          const rate = item.automationRate === undefined ? 'a-rate' : toEnum(item.automationRate, ['a-rate', 'k-rate'], what);
          if (min > max) throw dom('InvalidStateError', `${what}: minValue (${min}) is greater than maxValue (${max}) for parameter '${pname}'.`);
          if (def < min || def > max) throw dom('InvalidStateError', `${what}: defaultValue (${def}) is outside [${min}, ${max}] for parameter '${pname}'.`);
          descriptors.push({ name: pname, defaultValue: def, minValue: min, maxValue: max, automationRate: rate });
        }
      }
      aw.processors.set(name, { ctor: processorCtor, descriptors, moduleUrl: aw.currentModuleUrl });
    }

    const scope = Object.create(global);
    Object.defineProperties(scope, {
      AudioWorkletProcessor: { value: AudioWorkletProcessor, writable: true, configurable: true },
      registerProcessor: { value: registerProcessor, writable: true, configurable: true },
      currentFrame: { get() { return aw.inProcess ? aw.currentFrame : native.frame(cs.h); }, enumerable: true, configurable: true },
      currentTime: { get() { return (aw.inProcess ? aw.currentFrame : native.frame(cs.h)) / cs.rate; }, enumerable: true, configurable: true },
      sampleRate: { get() { return cs.rate; }, enumerable: true, configurable: true },
      renderQuantumSize: { get() { return cs.quantumSize; }, enumerable: true, configurable: true },
      port: { get() { return aw.scopePort; }, enumerable: true, configurable: true },
      self: { get() { return scope; }, enumerable: true, configurable: true },
      globalThis: { get() { return scope; }, enumerable: true, configurable: true },
    });
    aw.scope = scope;
    return aw;
  }

  class Worklet {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); }
    addModule(moduleURL, options = undefined) {
      let aw;
      try { aw = S(this); } catch (e) { return Promise.reject(e); }
      const what = "Failed to execute 'addModule' on 'Worklet'";
      if (arguments.length < 1) return Promise.reject(new TypeError(`${what}: 1 argument required.`));
      let opts;
      try { opts = dict(options, what); } catch (e) { return Promise.reject(e); }
      let resolved;
      try {
        const base = (global.location && global.location.href) || undefined;
        resolved = new global.URL(String(moduleURL), base).href;
      } catch (e) {
        return Promise.reject(dom('AbortError', `${what}: Invalid URL '${moduleURL}'.`));
      }
      if (aw.loadedModules.has(resolved)) return Promise.resolve();
      if (aw.loadingModules.has(resolved)) return aw.loadingModules.get(resolved);
      const fetchOpts = opts.credentials !== undefined ? { credentials: opts.credentials } : undefined;
      const p = global.fetch(resolved, fetchOpts).then((res) => {
        if (!res || !res.ok) throw dom('AbortError', `${what}: Failed to fetch module '${resolved}' (${res ? res.status : 'network error'}).`);
        return res.text();
      }).then((code) => {
        // Update timing info before module evaluation.
        aw.currentFrame = native.frame(aw.cs.h);
        const prevUrl = aw.currentModuleUrl;
        aw.currentModuleUrl = resolved;
        try {
          const fn = new Function('__awScope', 'with (__awScope) {\n' + code + '\n}');
          fn.call(aw.scope, aw.scope);
        } finally {
          aw.currentModuleUrl = prevUrl;
        }
        aw.loadedModules.add(resolved);
        aw.loadingModules.delete(resolved);
      }, (err) => {
        aw.loadingModules.delete(resolved);
        throw err;
      });
      aw.loadingModules.set(resolved, p);
      return p;
    }
  }

  class AudioWorklet extends Worklet {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); super(token); }
    get port() { return S(this).mainPort; }
  }

  function fireProcessorError(node, err, moduleUrl) {
    later(() => {
      const msg = String(err && err.message || err || 'AudioWorkletProcessor error');
      let lineno = 1;
      let colno = 1;
      if (err && typeof err.stack === 'string') {
        const m = err.stack.match(/:(\d+):(\d+)/);
        if (m) {
          lineno = parseInt(m[1], 10) || 1;
          colno = parseInt(m[2], 10) || 1;
        }
      }
      const ev = typeof global.ErrorEvent === 'function'
        ? new global.ErrorEvent('processorerror', { message: msg, filename: moduleUrl || '', lineno, colno, error: err })
        : Object.assign(new Event('processorerror'), { message: msg, filename: moduleUrl || '', lineno, colno, error: err });
      node.dispatchEvent(ev);
    });
  }

  class AudioWorkletNode extends AudioNode {
    constructor(context, name, options = undefined) {
      super(token);
      const what = "Failed to construct 'AudioWorkletNode'";
      if (arguments.length < 2) throw new TypeError(`${what}: 2 arguments required, but only ${arguments.length} present.`);
      if (!(context instanceof BaseAudioContext)) throw new TypeError(`${what}: parameter 1 is not of type 'BaseAudioContext'.`);
      const cs = S(context);
      const aw = cs.worklet ? S(cs.worklet) : null;
      const pname = String(name);
      const def = aw && aw.processors.get(pname);
      if (!def) throw dom('InvalidStateError', `${what}: AudioWorkletNode cannot be created: The node name '${pname}' is not defined in AudioWorkletGlobalScope.`);
      const opts = dict(options, what);
      const nIn = opts.numberOfInputs === undefined ? 1 : toULong(opts.numberOfInputs);
      const nOut = opts.numberOfOutputs === undefined ? 1 : toULong(opts.numberOfOutputs);
      if (nIn === 0 && nOut === 0) throw dom('NotSupportedError', `${what}: numberOfInputs and numberOfOutputs cannot both be 0.`);
      let outChannels;
      let explicitOut = null;
      if (opts.outputChannelCount !== undefined) {
        if (opts.outputChannelCount === null || typeof opts.outputChannelCount[Symbol.iterator] !== 'function') {
          throw new TypeError(`${what}: outputChannelCount is not iterable.`);
        }
        explicitOut = [];
        for (const x of opts.outputChannelCount) {
          const c = toULong(x);
          if (c === 0 || c > 32) throw dom('NotSupportedError', `${what}: outputChannelCount element (${c}) is outside the range [1, 32].`);
          explicitOut.push(c);
        }
        if (explicitOut.length !== nOut) throw dom('IndexSizeError', `${what}: outputChannelCount length (${explicitOut.length}) must equal numberOfOutputs (${nOut}).`);
        outChannels = explicitOut;
      } else {
        outChannels = nIn === 1 && nOut === 1 ? [null] : new Array(nOut).fill(1);
      }
      const ctorOpts = { numberOfInputs: nIn, numberOfOutputs: nOut };
      if (explicitOut) ctorOpts.outputChannelCount = explicitOut.slice();
      if (opts.parameterData !== undefined && opts.parameterData !== null) {
        if (typeof opts.parameterData !== 'object') throw new TypeError(`${what}: parameterData must be an object.`);
        ctorOpts.parameterData = cloneValue(opts.parameterData);
      }
      if (opts.processorOptions !== undefined) {
        ctorOpts.processorOptions = cloneValue(opts.processorOptions);
      }
      const paramDefs = def.descriptors.map((d) => [d.defaultValue, d.minValue, d.maxValue, d.automationRate === 'a-rate']);
      const id = native.worklet(cs.h, nIn, nOut, outChannels, paramDefs);
      const s = initNode(this, context, 'AudioWorklet', 0, opts, { id, nIn, nOut, count: 2, mode: 'max', interp: 'speakers' });
      const paramMap = new Map();
      def.descriptors.forEach((d, idx) => {
        const p = makeParam(cs, id, idx, d.defaultValue, d.minValue, d.maxValue, d.automationRate);
        paramMap.set(d.name, p);
      });
      if (opts.parameterData !== undefined && opts.parameterData !== null) {
        for (const [k, v] of Object.entries(opts.parameterData)) {
          const p = paramMap.get(k);
          if (p) p.value = toDouble(v, what);
        }
      }
      const [nodePort, procPort] = makePortPair();
      s.parameters = new AudioParamMap(token, paramMap);
      s.port = nodePort;
      s.descriptors = def.descriptors;
      s.moduleUrl = def.moduleUrl || '';
      s.active = true;
      s.activeSource = true;
      s.processor = null;
      s.aw = aw;
      aw.currentFrame = native.frame(cs.h);
      aw.pendingPort = procPort;
      try {
        s.processor = new def.ctor(ctorOpts);
      } catch (e) {
        aw.pendingPort = null;
        s.active = false;
        s.activeSource = false;
        fireProcessorError(this, e, s.moduleUrl);
      }
      cs.worklets.set(id, this);
      schedulePoll(cs);
    }
    get parameters() { return S(this).parameters; }
    get port() { return S(this).port; }
  }
  defineHandler(AudioWorkletNode.prototype, 'processorerror');

  function runWorkletQuantum(cs, id, frame, inputsBytes, outChannels, paramsBytes) {
    const node = cs.worklets.get(id);
    const emptyOut = outChannels.map((ch) => Array.from({ length: ch }, () => new Float32Array(QUANTUM)));
    if (!node) return emptyOut;
    const s = S(node);
    if (!s.active || !s.processor) return emptyOut;
    const hasActiveInput = inputsBytes.some((inp) => inp.length > 0);
    if (!s.activeSource && !hasActiveInput) {
      s.active = false;
      return emptyOut;
    }
    s.aw.currentFrame = frame;
    s.aw.inProcess = true;
    const inputs = inputsBytes.map((inp) => Object.freeze(inp.map((b) => new Float32Array(view(b)))));
    Object.freeze(inputs);
    const outputs = outChannels.map((ch) => Object.freeze(Array.from({ length: ch }, () => new Float32Array(QUANTUM))));
    Object.freeze(outputs);
    const parameters = {};
    s.descriptors.forEach((d, i) => {
      const raw = paramsBytes[i] ? new Float32Array(view(paramsBytes[i])) : new Float32Array([d.defaultValue]);
      parameters[d.name] = raw;
    });
    Object.freeze(parameters);
    let keep = false;
    try {
      const processFn = s.processor.process;
      if (typeof processFn !== 'function') throw new TypeError('AudioWorkletProcessor.process is not a function.');
      keep = !!processFn.call(s.processor, inputs, outputs, parameters);
    } catch (e) {
      s.active = false;
      s.activeSource = false;
      fireProcessorError(node, e, s.moduleUrl);
      return emptyOut;
    } finally {
      s.aw.inProcess = false;
    }
    s.activeSource = keep;
    if (!keep && !hasActiveInput) {
      s.active = false;
    }
    return outputs;
  }

  // ----- Contexts ----------------------------------------------------------------------------------
  // The polling loop: deliver `ended` events, ScriptProcessor blocks, and
  // real-time AudioWorklet quanta while the context has active nodes.
  function schedulePoll(cs) {
    if (cs.offline || cs.pollTimer || cs.control !== 'running') return;
    if (cs.active.size === 0 && cs.scripts.size === 0 && cs.worklets.size === 0) return;
    cs.pollTimer = setTimeoutO(() => {
      cs.pollTimer = 0;
      deliver(cs);
      schedulePoll(cs);
    }, 20);
  }
  function deliver(cs) {
    for (const id of native.events(cs.h)) {
      const node = cs.active.get(id);
      cs.active.delete(id);
      if (node) fire(node, 'ended');
    }
    for (const node of cs.scripts) {
      const s = S(node);
      let block;
      while ((block = native.scriptTake(cs.h, s.id))) {
        const input = makeBuffer(block[1].length, s.bufferSize, cs.rate, block[1].map((b) => new Float32Array(view(b))));
        const output = makeBuffer(s.outChannels, s.bufferSize, cs.rate);
        const e = new AudioProcessingEvent('audioprocess', { playbackTime: block[0], inputBuffer: input, outputBuffer: output });
        node.dispatchEvent(e);
        native.scriptPut(cs.h, s.id, S(output).arrays);
      }
    }
    if (!cs.offline && cs.worklets.size) {
      for (const [id] of cs.worklets) {
        let req;
        while ((req = native.workletTake(cs.h, id))) {
          const outs = runWorkletQuantum(cs, req[0], req[1], req[2], req[3], req[4]);
          native.workletPut(cs.h, id, outs);
        }
      }
    }
  }

  function parseRenderSizeHint(hint, rate, what) {
    if (hint === undefined) return QUANTUM;
    if (typeof hint === 'number') {
      const n = toULong(hint);
      const max = Math.floor(6 * rate);
      if (n < 1 || n > max) throw dom('NotSupportedError', `${what}: The renderSizeHint provided (${hint}) is outside the range [1, ${max}].`);
      return n;
    }
    toEnum(hint, ['default', 'hardware'], what);
    return QUANTUM;
  }

  class AudioSinkInfo {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); }
    get type() { return S(this).type; }
  }
  function makeSinkInfo(type) {
    const info = new AudioSinkInfo(token);
    slots.set(info, { type });
    return info;
  }

  class AudioPlaybackStats {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); }
    get averageLatency() { return S(this).averageLatency; }
    get minimumLatency() { return S(this).minimumLatency; }
    get maximumLatency() { return S(this).maximumLatency; }
    get totalDuration() { return S(this).totalDuration; }
    get underrunDuration() { return S(this).underrunDuration; }
    get underrunEvents() { return S(this).underrunEvents; }
    resetLatency() {
      const st = S(this);
      st.minimumLatency = st.averageLatency;
      st.maximumLatency = st.averageLatency;
    }
    toJSON() {
      const st = S(this);
      return {
        averageLatency: st.averageLatency,
        minimumLatency: st.minimumLatency,
        maximumLatency: st.maximumLatency,
        totalDuration: st.totalDuration,
        underrunDuration: st.underrunDuration,
        underrunEvents: st.underrunEvents,
      };
    }
  }
  function makePlaybackStats() {
    const p = new AudioPlaybackStats(token);
    slots.set(p, {
      averageLatency: 0,
      minimumLatency: 0,
      maximumLatency: 0,
      totalDuration: 0,
      underrunDuration: 0,
      underrunEvents: 0,
      accumDuration: 0,
      runStart: null,
      timer: 0,
    });
    return p;
  }
  function tickPlaybackStats(cs) {
    if (!cs.playbackStats) return;
    const st = S(cs.playbackStats);
    if (st.timer) {
      clearTimeoutO(st.timer);
      st.timer = 0;
    }
    if (cs.state !== 'running') {
      if (st.runStart !== null) {
        st.accumDuration += Math.max(0, (global.performance.now() - st.runStart) / 1000);
        st.totalDuration = st.accumDuration;
        st.runStart = null;
      }
      return;
    }
    const now = global.performance.now();
    if (st.runStart === null) st.runStart = now;
    const elapsed = st.accumDuration + Math.max(0, (now - st.runStart) / 1000);
    st.totalDuration = elapsed;
    const lat = 0.04;
    if (st.averageLatency === 0 && elapsed > 0) {
      st.averageLatency = lat;
      st.minimumLatency = lat;
      st.maximumLatency = lat;
    }
    st.timer = setTimeoutO(() => {
      st.timer = 0;
      tickPlaybackStats(cs);
    }, 200);
  }

  class BaseAudioContext extends EventTarget {
    constructor() { if (arguments[0] !== token) throw ILLEGAL(); super(); }
    get destination() { return S(this).destination; }
    get sampleRate() { return S(this).rate; }
    get currentTime() {
      const s = S(this);
      if (s.offline && s.quantumSize !== QUANTUM) return s.done / s.rate;
      return native.time(s.h);
    }
    get renderQuantumSize() { return S(this).quantumSize; }
    get listener() {
      const s = S(this);
      if (!s.listener) {
        const l = new AudioListener(token);
        const id = native.node(s.h, 'Listener', 0);
        const defs = [0, 0, 0, 0, 0, -1, 0, 1, 0];
        slots.set(l, { p: defs.map((d, i) => makeParam(s, id, i, d, -FLT_MAX, FLT_MAX, 'a-rate')) });
        s.listener = l;
      }
      return s.listener;
    }
    get state() { return S(this).state; }
    get audioWorklet() {
      const cs = S(this);
      if (!cs.worklet) {
        const w = new AudioWorklet(token);
        slots.set(w, initWorkletScope(cs));
        cs.worklet = w;
      }
      return cs.worklet;
    }
    createBuffer(numberOfChannels, length, sampleRate) {
      if (arguments.length < 3) throw new TypeError("Failed to execute 'createBuffer' on 'BaseAudioContext': 3 arguments required.");
      S(this);
      return new AudioBuffer({ numberOfChannels, length, sampleRate });
    }
    decodeAudioData(audioData, successCallback = undefined, errorCallback = undefined) {
      let s;
      try { s = S(this); } catch (e) { return Promise.reject(e); }
      const what = "Failed to execute 'decodeAudioData' on 'BaseAudioContext'";
      if (!(audioData instanceof ArrayBuffer)) return Promise.reject(new TypeError(`${what}: parameter 1 is not of type 'ArrayBuffer'.`));
      if (successCallback !== undefined && successCallback !== null && typeof successCallback !== 'function') {
        return Promise.reject(new TypeError(`${what}: parameter 2 is not of type 'Function'.`));
      }
      if (errorCallback !== undefined && errorCallback !== null && typeof errorCallback !== 'function') {
        return Promise.reject(new TypeError(`${what}: parameter 3 is not of type 'Function'.`));
      }
      if (audioData.detached) {
        const e = dom('DataCloneError', `${what}: Cannot decode detached ArrayBuffer`);
        return new Promise((_, reject) => {
          later(() => {
            if (typeof errorCallback === 'function') errorCallback(e);
            reject(e);
          });
        });
      }
      const r = native.decode(audioData, s.rate);
      return new Promise((resolve, reject) => {
        later(() => {
          if (typeof r === 'string') {
            const e = dom('EncodingError', 'Unable to decode audio data: ' + r);
            if (typeof errorCallback === 'function') errorCallback(e);
            reject(e);
            return;
          }
          const arrays = r[2].map((b) => view(b));
          const buffer = makeBuffer(arrays.length, arrays[0] ? arrays[0].length : 0, r[0], arrays);
          const bs = S(buffer);
          bs.handle = r[1];
          bs.dirty = false;
          if (typeof successCallback === 'function') successCallback(buffer);
          resolve(buffer);
        });
      });
    }
    createBufferSource() { return new AudioBufferSourceNode(this); }
    createConstantSource() { return new ConstantSourceNode(this); }
    createGain() { return new GainNode(this); }
    createDelay(maxDelayTime = undefined) { return new DelayNode(this, maxDelayTime === undefined ? {} : { maxDelayTime }); }
    createBiquadFilter() { return new BiquadFilterNode(this); }
    createIIRFilter(feedforward, feedback) {
      if (arguments.length < 2) throw new TypeError("Failed to execute 'createIIRFilter' on 'BaseAudioContext': 2 arguments required.");
      return new IIRFilterNode(this, { feedforward, feedback });
    }
    createWaveShaper() { return new WaveShaperNode(this); }
    createConvolver() { return new ConvolverNode(this); }
    createPanner() { return new PannerNode(this); }
    createDynamicsCompressor() { return new DynamicsCompressorNode(this); }
    createAnalyser() { return new AnalyserNode(this); }
    createOscillator() { return new OscillatorNode(this); }
    createStereoPanner() { return new StereoPannerNode(this); }
    createChannelSplitter(numberOfOutputs = undefined) { return new ChannelSplitterNode(this, numberOfOutputs === undefined ? {} : { numberOfOutputs }); }
    createChannelMerger(numberOfInputs = undefined) { return new ChannelMergerNode(this, numberOfInputs === undefined ? {} : { numberOfInputs }); }
    createPeriodicWave(real, imag, constraints = undefined) {
      if (arguments.length < 2) throw new TypeError("Failed to execute 'createPeriodicWave' on 'BaseAudioContext': 2 arguments required.");
      const c = dict(constraints, "Failed to execute 'createPeriodicWave' on 'BaseAudioContext'");
      return new PeriodicWave(this, { real, imag, disableNormalization: !!c.disableNormalization });
    }
    createScriptProcessor(bufferSize = undefined, numberOfInputChannels = undefined, numberOfOutputChannels = undefined) {
      const s = S(this);
      const what = "Failed to execute 'createScriptProcessor' on 'BaseAudioContext'";
      let size = bufferSize === undefined ? 0 : toULong(bufferSize);
      const ins = numberOfInputChannels === undefined ? 2 : toULong(numberOfInputChannels);
      const outs = numberOfOutputChannels === undefined ? 2 : toULong(numberOfOutputChannels);
      if (size === 0) size = Math.max(1024, s.quantumSize);
      if (![256, 512, 1024, 2048, 4096, 8192, 16384].includes(size)) throw dom('IndexSizeError', `${what}: buffer size (${size}) must be 0 or a power of two between 256 and 16384.`);
      if (size % s.quantumSize !== 0) throw dom('NotSupportedError', `${what}: buffer size (${size}) must be a multiple of renderQuantumSize (${s.quantumSize}).`);
      if (ins === 0 && outs === 0) throw dom('IndexSizeError', `${what}: number of input channels and output channels cannot both be zero.`);
      if (ins > 32) throw dom('IndexSizeError', `${what}: number of input channels (${ins}) exceeds maximum (32).`);
      if (outs > 32) throw dom('IndexSizeError', `${what}: number of output channels (${outs}) exceeds maximum (32).`);
      const node = new ScriptProcessorNode(token);
      const id = native.script(s.h, size, ins, outs);
      const ns = initNode(node, this, 'ScriptProcessor', 0, null, {
        id, nIn: 1, nOut: 1, count: Math.max(ins, 1), mode: 'explicit', interp: 'speakers',
        checkCount: (v, w) => { if (v !== ins) throw dom('NotSupportedError', `${w}: channelCount cannot be changed from ${ins} to ${v}`); },
        checkMode: (v, w) => { if (v !== 'explicit') throw dom('NotSupportedError', `${w}: channelCountMode cannot be changed from 'explicit' to '${v}'`); },
      });
      ns.bufferSize = size;
      ns.outChannels = Math.max(outs, 1);
      s.scripts.add(node);
      schedulePoll(s);
      return node;
    }
  }
  defineHandler(BaseAudioContext.prototype, 'statechange');

  function initContext(ctx, rate, channels, offline, quantumSize = QUANTUM) {
    const h = native.create(rate, channels);
    const cs = { h, rate: f32(rate), quantumSize, offline, state: 'suspended', control: 'suspended', sinkId: '', pendingSink: [], playbackStats: null, active: new Map(), scripts: new Set(), worklets: new Map(), worklet: null, pollTimer: 0, pendingResume: [], listener: null };
    slots.set(ctx, cs);
    const dest = new AudioDestinationNode(token);
    const ds = initNode(dest, ctx, 'Destination', 0, null, {
      id: 0, nIn: 1, nOut: 1, count: channels, mode: 'explicit', interp: 'speakers',
      checkCount: offline
        ? (v, w) => { if (v !== channels) throw dom('InvalidStateError', `${w}: Cannot change channel count of an OfflineAudioContext destination.`); }
        : (v, w) => { if (v > channels) throw dom('IndexSizeError', `${w}: The channel count provided (${v}) is outside the range [1, ${channels}].`); },
    });
    ds.maxChannels = channels;
    cs.destination = dest;
    return cs;
  }
  // Set the state attribute and queue a task to fire statechange, if it
  // changed (the spec queues the event after the promise settles).
  function setState(ctx, cs, state) {
    if (cs.state === state) return;
    cs.state = state;
    if (!cs.offline && cs.playbackStats) tickPlaybackStats(cs);
    later(() => fire(ctx, 'statechange'));
  }

  const waitingForActivation = new Set();
  function allowedToStart() {
    if (native.autoplayAllowed()) return true;
    const ua = global.navigator && global.navigator.userActivation;
    return !!(ua && ua.hasBeenActive);
  }
  function onActivation() {
    if (!allowedToStart()) return;
    for (const ctx of Array.from(waitingForActivation)) {
      waitingForActivation.delete(ctx);
      const cs = S(ctx);
      if (cs.control === 'running' && cs.state !== 'running' && cs.state !== 'closed') startRendering(ctx, cs);
    }
  }
  // Listen for an activation only once a context waits for one (a page
  // with listeners counts as live).
  let watchingActivation = false;
  function waitForActivation(ctx) {
    waitingForActivation.add(ctx);
    if (watchingActivation) return;
    watchingActivation = true;
    for (const type of ['click', 'keydown', 'pointerup', 'touchend', 'mousedown']) {
      global.addEventListener(type, onActivation, { capture: true });
    }
  }
  // Contexts that render are held, so they keep playing when unreferenced.
  const running = new Set();
  // "Start rendering" / "resume" control messages: the promises waiting
  // so far settle, then the state becomes running.
  function startRendering(ctx, cs) {
    const err = native.start(cs.h);
    const pending = cs.pendingResume;
    cs.pendingResume = [];
    if (typeof err === 'string') {
      later(() => { for (const p of pending) p.reject(dom('InvalidStateError', 'Cannot start the audio output: ' + err)); });
      return;
    }
    running.add(ctx);
    later(() => {
      if (cs.control === 'closed') {
        for (const p of pending) p.reject(dom('InvalidStateError', 'The AudioContext was closed.'));
        return;
      }
      if (cs.control !== 'running') {
        for (const p of pending) p.resolve();
        return;
      }
      for (const p of pending) p.resolve();
      setState(ctx, cs, 'running');
      schedulePoll(cs);
    });
  }

  class AudioContext extends BaseAudioContext {
    constructor(contextOptions = undefined) {
      super(token);
      const what = "Failed to construct 'AudioContext'";
      const opts = dict(contextOptions, what);
      if (opts.latencyHint !== undefined && typeof opts.latencyHint !== 'number') toEnum(opts.latencyHint, ['balanced', 'interactive', 'playback'], what);
      else if (typeof opts.latencyHint === 'number') toDouble(opts.latencyHint, what);
      let rate = 48000;
      if (opts.sampleRate !== undefined) {
        rate = toFloat(opts.sampleRate, what);
        if (!(rate >= 3000 && rate <= 768000)) throw dom('NotSupportedError', `${what}: The sample rate provided (${rate}) is outside the range [3000, 768000].`);
      }
      const quantumSize = parseRenderSizeHint(opts.renderSizeHint, rate, what);
      let initSink = '';
      let invalidSinkId = false;
      if (opts.sinkId !== undefined) {
        if (typeof opts.sinkId === 'string') {
          if (opts.sinkId !== '') invalidSinkId = true;
        } else if (opts.sinkId !== null && typeof opts.sinkId === 'object') {
          const stype = toEnum(opts.sinkId.type, ['none'], what);
          initSink = makeSinkInfo(stype);
        } else {
          throw new TypeError(`${what}: sinkId must be a string or AudioSinkOptions.`);
        }
      }
      const cs = initContext(this, rate, 2, false, quantumSize);
      cs.sinkId = initSink;
      cs.playbackStats = makePlaybackStats();
      if (invalidSinkId) {
        later(() => fire(this, 'error'));
      }
      if (allowedToStart()) {
        cs.control = 'running';
        startRendering(this, cs);
      }
    }
    get baseLatency() { const cs = S(this); return cs.quantumSize * 2 / cs.rate; }
    get outputLatency() { return S(this).state === 'running' ? 0.04 : 0; }
    get sinkId() { return S(this).sinkId; }
    get playbackStats() { return S(this).playbackStats; }
    setSinkId(sinkId) {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      const what = "Failed to execute 'setSinkId' on 'AudioContext'";
      if (arguments.length < 1) return Promise.reject(new TypeError(`${what}: 1 argument required.`));
      let nextSink;
      if (typeof sinkId === 'string') {
        nextSink = sinkId;
      } else if (sinkId !== null && typeof sinkId === 'object') {
        try {
          const stype = toEnum(sinkId.type, ['none'], what);
          nextSink = makeSinkInfo(stype);
        } catch (e) {
          return Promise.reject(e);
        }
      } else {
        return Promise.reject(new TypeError(`${what}: parameter 1 must be a string or AudioSinkOptions.`));
      }
      if (cs.control === 'closed') return Promise.reject(dom('InvalidStateError', `${what}: Cannot set sinkId on a closed AudioContext.`));
      if (typeof nextSink === 'string' && typeof cs.sinkId === 'string' && nextSink === cs.sinkId) {
        return Promise.resolve();
      }
      if (typeof nextSink === 'object' && typeof cs.sinkId === 'object' && nextSink.type === cs.sinkId.type) {
        return Promise.resolve();
      }
      if (typeof nextSink === 'string' && nextSink !== '') {
        return Promise.reject(dom('NotFoundError', `${what}: The audio output device '${nextSink}' was not found.`));
      }
      return new Promise((resolve, reject) => {
        const entry = { resolve, reject, settled: false };
        cs.pendingSink.push(entry);
        later(() => {
          const idx = cs.pendingSink.indexOf(entry);
          if (idx >= 0) cs.pendingSink.splice(idx, 1);
          if (entry.settled || cs.control === 'closed') {
            if (!entry.settled) {
              entry.settled = true;
              reject(dom('InvalidStateError', 'The AudioContext was closed.'));
            }
            return;
          }
          const wasRunning = cs.state === 'running';
          if (wasRunning) {
            cs.state = 'suspended';
            fire(this, 'statechange');
          }
          cs.sinkId = nextSink;
          entry.settled = true;
          resolve();
          later(() => {
            if (cs.control === 'closed') return;
            fire(this, 'sinkchange');
            if (wasRunning && cs.control === 'running') {
              later(() => {
                if (cs.control === 'running') setState(this, cs, 'running');
              });
            }
          });
        });
      });
    }
    getOutputTimestamp() {
      const cs = S(this);
      if (cs.state !== 'running') return { contextTime: 0, performanceTime: 0 };
      return { contextTime: native.heard(cs.h), performanceTime: global.performance.now() };
    }
    resume() {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      if (cs.control === 'closed') return Promise.reject(dom('InvalidStateError', "Failed to execute 'resume' on 'AudioContext': Cannot resume a closed AudioContext."));
      return new Promise((resolve, reject) => {
        cs.pendingResume.push({ resolve, reject });
        cs.control = 'running';
        if (!allowedToStart()) {
          waitForActivation(this);
          return;
        }
        startRendering(this, cs);
      });
    }
    suspend() {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      if (cs.control === 'closed') return Promise.reject(dom('InvalidStateError', "Failed to execute 'suspend' on 'AudioContext': Cannot suspend a closed AudioContext."));
      cs.control = 'suspended';
      native.suspend(cs.h);
      running.delete(this);
      waitingForActivation.delete(this);
      return new Promise((resolve, reject) => {
        later(() => {
          if (cs.control === 'closed') {
            reject(dom('InvalidStateError', 'The AudioContext was closed.'));
            return;
          }
          if (cs.control === 'suspended') {
            setState(this, cs, 'suspended');
          }
          resolve();
        });
      });
    }
    close() {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      if (cs.control === 'closed') return Promise.reject(dom('InvalidStateError', "Failed to execute 'close' on 'AudioContext': Cannot close a closed AudioContext."));
      cs.control = 'closed';
      native.close(cs.h);
      running.delete(this);
      waitingForActivation.delete(this);
      const pending = cs.pendingResume;
      cs.pendingResume = [];
      const pendingSink = cs.pendingSink;
      cs.pendingSink = [];
      return new Promise((resolve) => {
        later(() => {
          for (const p of pending) p.reject(dom('InvalidStateError', 'The AudioContext was closed.'));
          for (const p of pendingSink) {
            if (!p.settled) {
              p.settled = true;
              p.reject(dom('InvalidStateError', 'The AudioContext was closed.'));
            }
          }
          resolve();
          setState(this, cs, 'closed');
        });
      });
    }
    createMediaStreamDestination() { return new MediaStreamAudioDestinationNode(this); }
    createMediaStreamSource(mediaStream) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createMediaStreamSource' on 'AudioContext': 1 argument required.");
      return new MediaStreamAudioSourceNode(this, { mediaStream });
    }
    createMediaStreamTrackSource(mediaStreamTrack) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createMediaStreamTrackSource' on 'AudioContext': 1 argument required.");
      return new MediaStreamTrackAudioSourceNode(this, { mediaStreamTrack });
    }
    createMediaElementSource(mediaElement) {
      if (arguments.length < 1) throw new TypeError("Failed to execute 'createMediaElementSource' on 'AudioContext': 1 argument required.");
      return new MediaElementAudioSourceNode(this, { mediaElement });
    }
  }
  defineHandler(AudioContext.prototype, 'sinkchange');
  defineHandler(AudioContext.prototype, 'error');

  class OfflineAudioContext extends BaseAudioContext {
    constructor(contextOptions, length = undefined, sampleRate = undefined) {
      super(token);
      const what = "Failed to construct 'OfflineAudioContext'";
      let channels, len, rate, quantumSize = QUANTUM;
      if (arguments.length === 0) throw new TypeError(`${what}: 1 argument required, but only 0 present.`);
      if (arguments.length === 1) {
        const o = dict(contextOptions, what);
        // Web Audio 1.1: a null (or missing) length renders without end,
        // chunk by chunk.
        len = o.length === undefined || o.length === null ? null : toULong(o.length);
        channels = o.numberOfChannels === undefined ? 1 : toULong(o.numberOfChannels);
        if (o.sampleRate === undefined) throw new TypeError(`${what}: required member sampleRate is undefined.`);
        rate = toFloat(o.sampleRate, what);
        checkBufferArgs(channels, len === null ? 1 : len, rate, what);
        quantumSize = parseRenderSizeHint(o.renderSizeHint, rate, what);
      } else {
        if (arguments.length < 3) throw new TypeError(`${what}: 3 arguments required, but only ${arguments.length} present.`);
        channels = toULong(contextOptions);
        len = toULong(length);
        rate = toFloat(sampleRate, what);
        checkBufferArgs(channels, len, rate, what);
      }
      const cs = initContext(this, rate, channels, true, quantumSize);
      cs.length = len;
      cs.channels = channels;
      cs.started = false;
      cs.suspends = new Map();
      cs.done = 0;
      cs.committed = 0;
      cs.renderedFrames = 0;
      cs.chunks = [];
      cs.pumpQueued = false;
      cs.resumeRender = null;
    }
    get length() { return S(this).length; }
    startRendering(chunkSize = undefined) {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      const what = "Failed to execute 'startRendering' on 'OfflineAudioContext'";
      let chunk = null;
      try {
        if (chunkSize !== undefined && chunkSize !== null) chunk = toULong(chunkSize);
      } catch (e) { return Promise.reject(e); }
      if (cs.control === 'closed') return Promise.reject(dom('InvalidStateError', `${what}: the context is closed`));
      if (cs.length !== null && cs.committed >= cs.length) return Promise.reject(dom('InvalidStateError', `${what}: all ${cs.length} frames have already been rendered or are being rendered`));
      const qSize = cs.quantumSize;
      let len;
      if (cs.length === null) len = chunk === null ? qSize : Math.max(chunk, 1);
      else if (chunk !== null && cs.committed + chunk < cs.length) len = chunk;
      else len = cs.length - cs.committed;
      // Chunks are whole render quanta; the last chunk of a finite render
      // ends at the context's length.
      if (len % qSize && !(cs.length !== null && cs.committed + len === cs.length)) len = Math.ceil(len / qSize) * qSize;
      if (len === 0) len = qSize;
      const buffer = makeBuffer(cs.channels, len, cs.rate);
      const first = !cs.started;
      cs.started = true;
      const entry = { buffer, start: cs.committed, len };
      cs.committed += len;
      const promise = new Promise((resolve, reject) => { entry.resolve = resolve; entry.reject = reject; });
      cs.chunks.push(entry);
      if (first) {
        cs.control = 'running';
        setState(this, cs, 'running');
      }
      queuePump(this, cs);
      return promise;
    }
    resume() {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      if (cs.control === 'closed' || !cs.started) return Promise.reject(dom('InvalidStateError', "Failed to execute 'resume' on 'OfflineAudioContext': cannot resume an offline context that has not started or has finished"));
      cs.control = 'running';
      return new Promise((resolve) => {
        const go = cs.resumeRender;
        cs.resumeRender = null;
        later(() => {
          resolve();
          setState(this, cs, 'running');
          if (go) go();
        });
      });
    }
    suspend(suspendTime) {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      const what = "Failed to execute 'suspend' on 'OfflineAudioContext'";
      if (arguments.length < 1) return Promise.reject(new TypeError(`${what}: 1 argument required, but only 0 present.`));
      let t;
      try { t = toDouble(suspendTime, what); } catch (e) { return Promise.reject(e); }
      if (t < 0) return Promise.reject(dom('InvalidStateError', `${what}: negative suspend time (${t}) is not allowed`));
      const qSize = cs.quantumSize;
      const frame = Math.ceil(t * cs.rate / qSize) * qSize;
      if (cs.length !== null && frame >= cs.length) return Promise.reject(dom('InvalidStateError', `${what}: cannot schedule a suspend at frame ${frame} (${t} seconds) because it is greater than or equal to the total render duration of ${cs.length} frames`));
      if (cs.started && frame < cs.done) return Promise.reject(dom('InvalidStateError', `${what}: cannot schedule a suspend at frame ${frame} (${t} seconds) because it is earlier than the current frame of ${cs.done}`));
      if (cs.started && frame === cs.done && cs.chunks.length) return Promise.reject(dom('InvalidStateError', `${what}: cannot schedule a suspend at frame ${frame} (${t} seconds) because it is earlier than the current frame of ${cs.done}`));
      if (cs.suspends.has(frame)) return Promise.reject(dom('InvalidStateError', `${what}: cannot schedule more than one suspend at frame ${frame} (${t} seconds)`));
      return new Promise((resolve, reject) => cs.suspends.set(frame, { resolve, reject }));
    }
    close() {
      let cs;
      try { cs = S(this); } catch (e) { return Promise.reject(e); }
      if (cs.control === 'closed') return Promise.reject(dom('InvalidStateError', "Failed to execute 'close' on 'OfflineAudioContext': the context is already closed"));
      cs.control = 'closed';
      const chunks = cs.chunks;
      cs.chunks = [];
      const suspends = Array.from(cs.suspends.values());
      cs.suspends.clear();
      cs.resumeRender = null;
      native.close(cs.h);
      return new Promise((resolve) => {
        later(() => {
          for (const c of chunks) c.reject(dom('AbortError', 'The OfflineAudioContext was closed before the rendering finished.'));
          for (const p of suspends) p.reject(dom('InvalidStateError', 'The OfflineAudioContext was closed before it reached the suspend time.'));
          resolve();
          setState(this, cs, 'closed');
        });
      });
    }
  }
  defineHandler(OfflineAudioContext.prototype, 'complete');

  function queuePump(ctx, cs) {
    if (cs.pumpQueued || cs.resumeRender) return;
    cs.pumpQueued = true;
    later(() => {
      cs.pumpQueued = false;
      renderOffline(ctx, cs);
    });
  }

  // Render the queued chunks of an offline context: up to the next suspend
  // point, in blocks of the smallest ScriptProcessor buffer when there are
  // script nodes. A suspend is applied before the quantum at its frame is
  // rendered, so one at a chunk boundary waits for the next chunk.
  function renderOffline(ctx, cs) {
    for (;;) {
      if (cs.control === 'closed') return;
      const entry = cs.chunks[0];
      if (!entry) return;
      const pendingSuspend = cs.suspends.get(cs.done);
      if (pendingSuspend) {
        cs.suspends.delete(cs.done);
        cs.control = 'suspended';
        setState(ctx, cs, 'suspended');
        cs.resumeRender = () => renderOffline(ctx, cs);
        pendingSuspend.resolve();
        return;
      }
      const end = entry.start + entry.len;
      let target = end;
      for (const f of cs.suspends.keys()) if (f > cs.done && f < target) target = f;
      if (cs.scripts.size) {
        let size = Infinity;
        for (const n of cs.scripts) size = Math.min(size, S(n).bufferSize);
        target = Math.min(target, (Math.floor(cs.done / size) + 1) * size);
      }
      const want = target - cs.done;
      if (want > 0) {
        const frames = cs.quantumSize === QUANTUM ? Math.ceil(want / QUANTUM) * QUANTUM : want;
        const workletCb = cs.worklets.size
          ? (id, frame, inputsBytes, outChannels, paramsBytes) => runWorkletQuantum(cs, id, frame, inputsBytes, outChannels, paramsBytes)
          : null;
        const out = native.render(cs.h, frames, workletCb);
        const arrays = S(entry.buffer).arrays;
        const at = cs.done - entry.start;
        for (let c = 0; c < arrays.length; c++) {
          const v = view(out[c]);
          const n = Math.min(v.length, entry.len - at);
          arrays[c].set(v.subarray(0, n), at);
        }
        cs.done += frames;
      }
      deliver(cs);
      if (cs.done >= end) {
        cs.chunks.shift();
        finishChunk(ctx, cs, entry);
      }
    }
  }
  function finishChunk(ctx, cs, entry) {
    S(entry.buffer).dirty = true;
    later(() => {
      if (cs.control === 'closed' && cs.state === 'closed') return;
      entry.resolve(entry.buffer);
      cs.renderedFrames += entry.len;
      if (cs.length !== null && cs.renderedFrames >= cs.length) {
        // Closed before the promise reactions run; the events follow.
        cs.control = 'closed';
        setState(ctx, cs, 'closed');
        later(() => ctx.dispatchEvent(new OfflineAudioCompletionEvent('complete', { renderedBuffer: entry.buffer })));
      }
    });
  }

  const classes = {
    BaseAudioContext, AudioContext, OfflineAudioContext, OfflineAudioCompletionEvent, AudioProcessingEvent,
    AudioSinkInfo, AudioPlaybackStats,
    AudioBuffer, AudioParam, AudioParamMap, AudioNode, AudioScheduledSourceNode, AudioDestinationNode, AudioListener,
    OscillatorNode, ConstantSourceNode, AudioBufferSourceNode, GainNode, DelayNode, BiquadFilterNode, IIRFilterNode,
    DynamicsCompressorNode, AnalyserNode, ChannelSplitterNode, ChannelMergerNode, StereoPannerNode, WaveShaperNode,
    ScriptProcessorNode, MediaElementAudioSourceNode, PeriodicWave, ConvolverNode, PannerNode,
    MediaStreamAudioDestinationNode, MediaStreamAudioSourceNode, MediaStreamTrackAudioSourceNode,
    Worklet, AudioWorklet, AudioWorkletNode,
  };
  for (const [name, C] of Object.entries(classes)) {
    Object.defineProperty(C, 'name', { value: name, configurable: true });
    // WebIDL members are enumerable (class members are not).
    for (const key of Object.getOwnPropertyNames(C.prototype)) {
      if (key === 'constructor') continue;
      const d = Object.getOwnPropertyDescriptor(C.prototype, key);
      d.enumerable = true;
      Object.defineProperty(C.prototype, key, d);
    }
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(global, name, { value: C, writable: true, configurable: true });
  }
})(globalThis, globalThis.__webaudio);
delete globalThis.__webaudio;
