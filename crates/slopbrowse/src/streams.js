// WHATWG Streams Standard (ReadableStream, WritableStream, TransformStream,
// ReadableByteStreamController, BYOB readers/requests, Queuing Strategies).
// Loaded before prelude.js; prelude.js invokes and deletes `__installStreams`.
(function (rootGlobal) {
  'use strict';

  const _Object = Object;
  const _defineProperty = Object.defineProperty;
  const _defineProperties = Object.defineProperties;
  const _getPrototypeOf = Object.getPrototypeOf;
  const _setPrototypeOf = Object.setPrototypeOf;
  const _create = Object.create;
  const _Promise = Promise;
  const _PromiseThen = Promise.prototype.then;
  const _TypeError = TypeError;
  const _RangeError = RangeError;
  const _Array = Array;
  const _ArrayFrom = Array.from;
  const _ArrayPush = Array.prototype.push;
  const _ArrayShift = Array.prototype.shift;
  const _ArraySplice = Array.prototype.splice;
  const _ArrayIndexOf = Array.prototype.indexOf;
  const _ArrayBuffer = ArrayBuffer;
  const _ArrayBufferIsView = ArrayBuffer.isView;
  const _ArrayBufferTransfer = ArrayBuffer.prototype.transfer;
  const _ArrayBufferDetached = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'detached')?.get;
  const _ArrayBufferResizable = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'resizable')?.get;
  const _ArrayBufferByteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength')?.get;
  const _Uint8Array = Uint8Array;
  const _DataView = DataView;
  const _FunctionCall = Function.prototype.call;
  const _FunctionApply = Function.prototype.apply;
  const _Number = Number;
  const _NumberIsNaN = Number.isNaN;
  const _NumberIsFinite = Number.isFinite;
  const _MathMin = Math.min;
  const _MathFloor = Math.floor;
  const _MathTrunc = Math.trunc;
  const _SymbolAsyncIterator = Symbol.asyncIterator;
  const _SymbolIterator = Symbol.iterator;
  const _SymbolToStringTag = Symbol.toStringTag;
  const _WeakMap = WeakMap;
  const _WeakMapGet = WeakMap.prototype.get;
  const _WeakMapSet = WeakMap.prototype.set;
  const _WeakMapHas = WeakMap.prototype.has;
  const _SharedArrayBuffer = typeof SharedArrayBuffer === 'function' ? SharedArrayBuffer : null;

  const AsyncIteratorPrototype = _getPrototypeOf(_getPrototypeOf(_getPrototypeOf((async function* () {})())));

  // Internal promise helpers immune to Promise.prototype.then / Object.prototype.then tampering.
  const _noop = () => {};
  const _resolvedUndefined = new _Promise(res => { res(undefined); });
  function newPromiseCapability() {
    let resolve, reject;
    const promise = new _Promise((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
  }
  function promiseResolvedWith(value) {
    if (value === undefined) return _resolvedUndefined;
    return new _Promise(res => { res(value); });
  }
  function promiseRejectedWith(reason) {
    return new _Promise((_, rej) => { rej(reason); });
  }
  function newPromiseCapabilityInRealm(rCtx) {
    const P = (rCtx && rCtx.Promise) || _Promise;
    let resolve, reject;
    const promise = new P((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
  }
  function promiseResolvedWithInRealm(rCtx, value) {
    const P = (rCtx && rCtx.Promise) || _Promise;
    if (value === undefined && P === _Promise) return _resolvedUndefined;
    return new P(res => { res(value); });
  }
  function promiseRejectedWithInRealm(rCtx, reason) {
    const P = (rCtx && rCtx.Promise) || _Promise;
    return new P((_, rej) => { rej(reason); });
  }
  function createIterResult(value, done, realm) {
    if (!realm || realm.ObjectProto === _Object.prototype) {
      return { value, done };
    }
    const obj = _create(realm.ObjectProto);
    _defineProperties(obj, {
      value: { value, writable: true, enumerable: true, configurable: true },
      done: { value: done, writable: true, enumerable: true, configurable: true },
    });
    return obj;
  }
  function enqueueMicrotask(fn) {
    _FunctionCall.call(_PromiseThen, _resolvedUndefined, fn);
  }
  function uponPromise(promise, onFulfilled, onRejected) {
    const derived = _FunctionCall.call(_PromiseThen, promise, onFulfilled, onRejected);
    // Mark derived promise handled so internal listeners never trigger unhandledrejection.
    _FunctionCall.call(_PromiseThen, derived, undefined, _noop);
  }
  function uponFulfillment(promise, onFulfilled) {
    uponPromise(promise, onFulfilled, undefined);
  }
  function uponRejection(promise, onRejected) {
    uponPromise(promise, undefined, onRejected);
  }
  function transformPromiseWith(promise, fulfillmentHandler, rejectionHandler) {
    return _FunctionCall.call(_PromiseThen, promise, fulfillmentHandler, rejectionHandler);
  }
  function setPromiseIsHandledToTrue(promise) {
    _FunctionCall.call(_PromiseThen, promise, undefined, _noop);
  }
  function promiseCall(F, V, args) {
    try {
      const result = _FunctionApply.call(F, V, args);
      return promiseResolvedWith(result);
    } catch (e) {
      return promiseRejectedWith(e);
    }
  }
  function promiseAll(promises) {
    return new _Promise((resolve, reject) => {
      const len = promises.length;
      if (len === 0) { resolve([]); return; }
      const results = new _Array(len);
      let remaining = len;
      for (let i = 0; i < len; i++) {
        uponPromise(promises[i], v => {
          results[i] = v;
          if (--remaining === 0) resolve(results);
        }, reject);
      }
    });
  }

  function typeIsObject(x) {
    return (typeof x === 'object' && x !== null) || typeof x === 'function';
  }
  function isNonNegativeNumber(v) {
    return typeof v === 'number' && !_NumberIsNaN(v) && v >= 0;
  }
  function isFiniteNonNegativeNumber(v) {
    return typeof v === 'number' && _NumberIsFinite(v) && v >= 0;
  }
  function validateAndNormalizeHighWaterMark(hwm) {
    hwm = _Number(hwm);
    if (_NumberIsNaN(hwm) || hwm < 0) {
      throw new _RangeError('Invalid highWaterMark');
    }
    return hwm;
  }
  function extractHighWaterMark(strategy, defaultHWM) {
    if (strategy.highWaterMark === undefined) return defaultHWM;
    return validateAndNormalizeHighWaterMark(strategy.highWaterMark);
  }
  function makeSizeAlgorithmFromSizeFunction(size) {
    if (size === undefined) return () => 1;
    if (typeof size !== 'function') throw new _TypeError('size must be a function');
    return chunk => _FunctionCall.call(size, undefined, chunk);
  }
  function extractSizeAlgorithm(strategy) {
    return makeSizeAlgorithmFromSizeFunction(strategy.size);
  }
  function convertQueuingStrategy(strategy) {
    if (strategy === undefined || strategy === null) return { highWaterMark: undefined, size: undefined };
    if (!typeIsObject(strategy)) throw new _TypeError('QueuingStrategy must be an object');
    // WebIDL lexicographical dictionary order: highWaterMark, size.
    const highWaterMark = strategy.highWaterMark;
    const size = strategy.size;
    if (size !== undefined && typeof size !== 'function') {
      throw new _TypeError('QueuingStrategy.size must be a function');
    }
    return {
      highWaterMark: highWaterMark === undefined ? undefined : _Number(highWaterMark),
      size,
    };
  }
  function enforceRangeUnsignedLongLong(v) {
    const num = _Number(v);
    if (!_NumberIsFinite(num)) throw new _TypeError('Value is not a finite number');
    const int = _MathTrunc(num);
    if (int < 0 || int > 9007199254740991) throw new _TypeError('Value is out of unsigned long long range');
    return int === 0 ? 0 : int;
  }

  // Queue-with-sizes (§7.2)
  function enqueueValueWithSize(container, value, size) {
    size = _Number(size);
    if (!isFiniteNonNegativeNumber(size)) {
      throw new _RangeError('Chunk size must be a finite, non-negative number');
    }
    _FunctionCall.call(_ArrayPush, container._queue, { value, size });
    container._queueTotalSize += size;
  }
  function dequeueValue(container) {
    const pair = _FunctionCall.call(_ArrayShift, container._queue);
    container._queueTotalSize -= pair.size;
    if (container._queueTotalSize < 0) container._queueTotalSize = 0;
    return pair.value;
  }
  function peekQueueValue(container) {
    return container._queue[0].value;
  }
  function resetQueue(container) {
    container._queue = [];
    container._queueTotalSize = 0;
  }

  // ArrayBuffer helpers for ReadableByteStreamController
  function isSharedArrayBuffer(buf) {
    return _SharedArrayBuffer !== null && buf instanceof _SharedArrayBuffer;
  }
  function isDetachedBuffer(buf) {
    if (isSharedArrayBuffer(buf)) return false;
    try {
      return _ArrayBufferDetached ? !!_FunctionCall.call(_ArrayBufferDetached, buf) : false;
    } catch (e) {
      return false;
    }
  }
  function isResizableBuffer(buf) {
    try {
      return _ArrayBufferResizable ? !!_FunctionCall.call(_ArrayBufferResizable, buf) : false;
    } catch (e) {
      return false;
    }
  }
  function arrayBufferByteLength(buf) {
    if (isSharedArrayBuffer(buf)) return buf.byteLength;
    return _ArrayBufferByteLength ? _FunctionCall.call(_ArrayBufferByteLength, buf) : buf.byteLength;
  }
  function canTransferArrayBuffer(buf) {
    if (!(buf instanceof _ArrayBuffer)) return false;
    if (isDetachedBuffer(buf)) return false;
    return true;
  }
  function transferArrayBuffer(buf) {
    if (!canTransferArrayBuffer(buf)) throw new _TypeError('Cannot transfer ArrayBuffer');
    return _FunctionCall.call(_ArrayBufferTransfer, buf);
  }
  function cloneAsUint8Array(view) {
    const buffer = view.buffer;
    const byteOffset = view.byteOffset;
    const byteLength = view.byteLength;
    const src = new _Uint8Array(buffer, byteOffset, byteLength);
    const out = new _Uint8Array(byteLength);
    out.set(src);
    return out;
  }
  function isDataView(view) {
    return view instanceof _DataView;
  }
  function getViewConstructor(view) {
    if (isDataView(view)) return _DataView;
    const tag = view[_SymbolToStringTag];
    switch (tag) {
      case 'Int8Array': return Int8Array;
      case 'Uint8Array': return Uint8Array;
      case 'Uint8ClampedArray': return Uint8ClampedArray;
      case 'Int16Array': return Int16Array;
      case 'Uint16Array': return Uint16Array;
      case 'Int32Array': return Int32Array;
      case 'Uint32Array': return Uint32Array;
      case 'Float32Array': return Float32Array;
      case 'Float64Array': return Float64Array;
      case 'BigInt64Array': return typeof BigInt64Array === 'function' ? BigInt64Array : Uint8Array;
      case 'BigUint64Array': return typeof BigUint64Array === 'function' ? BigUint64Array : Uint8Array;
      case 'Float16Array': return typeof Float16Array === 'function' ? Float16Array : Uint8Array;
      default: return Uint8Array;
    }
  }
  function getViewElementSize(view) {
    if (isDataView(view)) return 1;
    return view.BYTES_PER_ELEMENT || 1;
  }

  function defineToStringTag(ctor, name) {
    _defineProperty(ctor.prototype, _SymbolToStringTag, {
      value: name, writable: false, enumerable: false, configurable: true,
    });
    const protoKeys = _Object.getOwnPropertyNames(ctor.prototype);
    for (let i = 0; i < protoKeys.length; i++) {
      const k = protoKeys[i];
      if (k === 'constructor') continue;
      const d = _Object.getOwnPropertyDescriptor(ctor.prototype, k);
      if (d && d.configurable && !d.enumerable) {
        d.enumerable = true;
        _defineProperty(ctor.prototype, k, d);
      }
    }
    const staticKeys = _Object.getOwnPropertyNames(ctor);
    for (let i = 0; i < staticKeys.length; i++) {
      const k = staticKeys[i];
      if (k === 'length' || k === 'name' || k === 'prototype') continue;
      const d = _Object.getOwnPropertyDescriptor(ctor, k);
      if (d && d.configurable && !d.enumerable) {
        d.enumerable = true;
        _defineProperty(ctor, k, d);
      }
    }
  }

  // Per-realm Queuing Strategies factory (used for main global, workers, and iframes).
  function makeQueuingStrategies(realm, realmFn) {
    const countHwmMap = new _WeakMap();
    const byteHwmMap = new _WeakMap();
    const countSize = realmFn
      ? realmFn('size', 0, function () { return 1; })
      : ({ size() { return 1; } }).size;
    const byteLengthSize = realmFn
      ? realmFn('size', 1, function (chunk) { return chunk.byteLength; })
      : ({ size(chunk) { return chunk.byteLength; } }).size;

    const TypeErr = (realm && realm.TypeError) || _TypeError;
    const ObjProto = (realm && realm.Object && realm.Object.prototype) || _Object.prototype;

    function parseInit(init) {
      if (!typeIsObject(init)) throw new TypeErr('QueuingStrategyInit must be an object');
      const hwm = init.highWaterMark;
      if (hwm === undefined) throw new TypeErr('highWaterMark is required');
      return _Number(hwm);
    }

    class CountQueuingStrategy {
      constructor(init) {
        const hwm = parseInit(init);
        _FunctionCall.call(_WeakMapSet, countHwmMap, this, hwm);
      }
      get highWaterMark() {
        if (!_FunctionCall.call(_WeakMapHas, countHwmMap, this)) {
          throw new TypeErr('Illegal invocation');
        }
        return _FunctionCall.call(_WeakMapGet, countHwmMap, this);
      }
      get size() {
        if (!_FunctionCall.call(_WeakMapHas, countHwmMap, this)) {
          throw new TypeErr('Illegal invocation');
        }
        return countSize;
      }
    }
    defineToStringTag(CountQueuingStrategy, 'CountQueuingStrategy');

    class ByteLengthQueuingStrategy {
      constructor(init) {
        const hwm = parseInit(init);
        _FunctionCall.call(_WeakMapSet, byteHwmMap, this, hwm);
      }
      get highWaterMark() {
        if (!_FunctionCall.call(_WeakMapHas, byteHwmMap, this)) {
          throw new TypeErr('Illegal invocation');
        }
        return _FunctionCall.call(_WeakMapGet, byteHwmMap, this);
      }
      get size() {
        if (!_FunctionCall.call(_WeakMapHas, byteHwmMap, this)) {
          throw new TypeErr('Illegal invocation');
        }
        return byteLengthSize;
      }
    }
    defineToStringTag(ByteLengthQueuingStrategy, 'ByteLengthQueuingStrategy');

    if (realm && realm !== rootGlobal && ObjProto !== _Object.prototype) {
      try {
        _setPrototypeOf(CountQueuingStrategy.prototype, ObjProto);
        _setPrototypeOf(ByteLengthQueuingStrategy.prototype, ObjProto);
      } catch (e) {}
    }
    return { CountQueuingStrategy, ByteLengthQueuingStrategy };
  }

  // Private constructor guard token.
  const INTERNAL = Symbol('streams-internal');

  // Internal slot maps (brand-check safe and hidden from user inspection).
  const rsSlot = new _WeakMap();
  const rsDefReaderSlot = new _WeakMap();
  const rsByobReaderSlot = new _WeakMap();
  const rsDefCtrlSlot = new _WeakMap();
  const rsByteCtrlSlot = new _WeakMap();
  const rsByobReqSlot = new _WeakMap();
  const wsSlot = new _WeakMap();
  const wsWriterSlot = new _WeakMap();
  const wsCtrlSlot = new _WeakMap();
  const tsSlot = new _WeakMap();
  const tsCtrlSlot = new _WeakMap();

  function getRS(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, rsSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a ReadableStream');
    return s;
  }
  function isRS(x) { return _FunctionCall.call(_WeakMapHas, rsSlot, x); }
  function getRSDefReader(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, rsDefReaderSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a ReadableStreamDefaultReader');
    return s;
  }
  function getRSByobReader(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, rsByobReaderSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a ReadableStreamBYOBReader');
    return s;
  }
  function getRSDefCtrl(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, rsDefCtrlSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a ReadableStreamDefaultController');
    return s;
  }
  function getRSByteCtrl(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, rsByteCtrlSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a ReadableByteStreamController');
    return s;
  }
  function getRSByobReq(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, rsByobReqSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a ReadableStreamBYOBRequest');
    return s;
  }
  function getWS(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, wsSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a WritableStream');
    return s;
  }
  function isWS(x) { return _FunctionCall.call(_WeakMapHas, wsSlot, x); }
  function getWSWriter(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, wsWriterSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a WritableStreamDefaultWriter');
    return s;
  }
  function getWSCtrl(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, wsCtrlSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a WritableStreamDefaultController');
    return s;
  }
  function getTS(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, tsSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a TransformStream');
    return s;
  }
  function getTSCtrl(x, TypeErr = _TypeError) {
    const s = _FunctionCall.call(_WeakMapGet, tsCtrlSlot, x);
    if (!s) throw new TypeErr('Illegal invocation: not a TransformStreamDefaultController');
    return s;
  }

  function installStreams(targetGlobal, deps) {
    const getAbortController = () => (deps && deps.getAbortController ? deps.getAbortController() : targetGlobal.AbortController);
    const isAbortSignal = s => (deps && deps.isAbortSignal ? deps.isAbortSignal(s) : (s instanceof targetGlobal.AbortSignal));
    const getDOMException = () => (deps && deps.getDOMException ? deps.getDOMException() : targetGlobal.DOMException);

    let mainRealmCtx = null;

    // =========================================================================
    // ReadableStream Abstract Operations (§4.3)
    // =========================================================================

    function initializeReadableStream(stream, realm) {
      const state = {
        _stream: stream,
        _state: 'readable',
        _reader: undefined,
        _storedError: undefined,
        _disturbed: false,
        _controller: undefined, // controller state object
        _realm: realm || mainRealmCtx,
        _isOwning: false,
      };
      _FunctionCall.call(_WeakMapSet, rsSlot, stream, state);
      return state;
    }

    function isReadableStreamLocked(rs) {
      return rs._reader !== undefined;
    }

    function readableStreamHasDefaultReader(rs) {
      return rs._reader !== undefined && rs._reader._kind === 'default';
    }

    function readableStreamHasBYOBReader(rs) {
      return rs._reader !== undefined && rs._reader._kind === 'byob';
    }

    function readableStreamGetNumReadRequests(rs) {
      return rs._reader._readRequests.length;
    }

    function readableStreamGetNumReadIntoRequests(rs) {
      return rs._reader._readIntoRequests.length;
    }

    function readableStreamAddReadRequest(rs, readRequest) {
      _FunctionCall.call(_ArrayPush, rs._reader._readRequests, readRequest);
    }

    function readableStreamAddReadIntoRequest(rs, readRequest) {
      _FunctionCall.call(_ArrayPush, rs._reader._readIntoRequests, readRequest);
    }

    function readableStreamFulfillReadRequest(rs, chunk, done) {
      const readRequest = _FunctionCall.call(_ArrayShift, rs._reader._readRequests);
      if (done) readRequest.closeSteps();
      else readRequest.chunkSteps(chunk);
    }

    function readableStreamFulfillReadIntoRequest(rs, chunk, done) {
      const readIntoRequest = _FunctionCall.call(_ArrayShift, rs._reader._readIntoRequests);
      if (done) readIntoRequest.closeSteps(chunk);
      else readIntoRequest.chunkSteps(chunk);
    }

    function readableStreamClose(rs, callRealm) {
      rs._state = 'closed';
      const reader = rs._reader;
      if (reader === undefined) return;
      reader._closedPromiseCap.resolve(undefined);
      if (reader._kind === 'default') {
        const requests = reader._readRequests;
        reader._readRequests = [];
        for (let i = 0; i < requests.length; i++) {
          requests[i].closeSteps(callRealm);
        }
      }
    }

    function readableStreamError(rs, e) {
      rs._state = 'errored';
      rs._storedError = e;
      const reader = rs._reader;
      if (reader === undefined) return;
      reader._closedPromiseCap.reject(e);
      setPromiseIsHandledToTrue(reader._closedPromiseCap.promise);
      if (reader._kind === 'default') {
        readableStreamDefaultReaderErrorReadRequests(reader, e);
      } else {
        readableStreamBYOBReaderErrorReadIntoRequests(reader, e);
      }
    }

    function readableStreamCancel(rs, reason, callRealm) {
      rs._disturbed = true;
      if (rs._state === 'closed') return promiseResolvedWithInRealm(callRealm, undefined);
      if (rs._state === 'errored') return promiseRejectedWithInRealm(callRealm, rs._storedError);
      readableStreamClose(rs, callRealm);
      const reader = rs._reader;
      if (reader !== undefined && reader._kind === 'byob') {
        const requests = reader._readIntoRequests;
        reader._readIntoRequests = [];
        for (let i = 0; i < requests.length; i++) {
          requests[i].closeSteps(undefined);
        }
      }
      const sourceCancelPromise = rs._controller._cancelSteps(reason);
      if (callRealm && callRealm.Promise && callRealm.Promise !== _Promise) {
        return new callRealm.Promise((resolve, reject) => {
          uponPromise(sourceCancelPromise, () => resolve(undefined), reject);
        });
      }
      return transformPromiseWith(sourceCancelPromise, () => undefined);
    }

    function readableStreamReaderGenericInitialize(readerState, rs, readerRealm) {
      readerState._stream = rs;
      readerState._realm = readerRealm || rs._realm || mainRealmCtx;
      rs._reader = readerState;
      const cap = newPromiseCapabilityInRealm(readerState._realm);
      readerState._closedPromiseCap = cap;
      if (rs._state === 'readable') {
        // leave pending
      } else if (rs._state === 'closed') {
        cap.resolve(undefined);
      } else {
        cap.reject(rs._storedError);
        setPromiseIsHandledToTrue(cap.promise);
      }
    }

    function readableStreamReaderGenericCancel(readerState, reason, callRealm) {
      const rs = readerState._stream;
      return readableStreamCancel(rs, reason, callRealm);
    }

    function readableStreamReaderGenericRelease(readerState) {
      const rs = readerState._stream;
      const e = new _TypeError('Reader lock was released');
      if (rs._state === 'readable') {
        readerState._closedPromiseCap.reject(e);
      } else {
        readerState._closedPromiseCap = newPromiseCapability();
        readerState._closedPromiseCap.reject(e);
      }
      setPromiseIsHandledToTrue(readerState._closedPromiseCap.promise);
      rs._controller._releaseSteps();
      rs._reader = undefined;
      readerState._stream = undefined;
    }

    function readableStreamDefaultReaderErrorReadRequests(readerState, e) {
      const requests = readerState._readRequests;
      readerState._readRequests = [];
      for (let i = 0; i < requests.length; i++) {
        requests[i].errorSteps(e);
      }
    }

    function readableStreamBYOBReaderErrorReadIntoRequests(readerState, e) {
      const requests = readerState._readIntoRequests;
      readerState._readIntoRequests = [];
      for (let i = 0; i < requests.length; i++) {
        requests[i].errorSteps(e);
      }
    }

    function readableStreamDefaultReaderRead(readerState, readRequest) {
      const rs = readerState._stream;
      rs._disturbed = true;
      if (rs._state === 'closed') {
        readRequest.closeSteps();
      } else if (rs._state === 'errored') {
        readRequest.errorSteps(rs._storedError);
      } else {
        rs._controller._pullSteps(readRequest);
      }
    }

    function readableStreamDefaultReaderRelease(readerState) {
      readableStreamReaderGenericRelease(readerState);
      readableStreamDefaultReaderErrorReadRequests(readerState, new _TypeError('Reader lock was released'));
    }

    function readableStreamBYOBReaderRelease(readerState) {
      readableStreamReaderGenericRelease(readerState);
      readableStreamBYOBReaderErrorReadIntoRequests(readerState, new _TypeError('Reader lock was released'));
    }

    function acquireReadableStreamDefaultReader(rs) {
      const realm = rs._realm || mainRealmCtx;
      const r = new realm.ReadableStreamDefaultReader(INTERNAL, rs);
      return getRSDefReader(r);
    }

    function acquireReadableStreamBYOBReader(rs) {
      const realm = rs._realm || mainRealmCtx;
      const r = new realm.ReadableStreamBYOBReader(INTERNAL, rs);
      return getRSByobReader(r);
    }

    // =========================================================================
    // ReadableStreamDefaultController Abstract Operations (§4.6)
    // =========================================================================

    function readableStreamDefaultControllerClearAlgorithms(ctrl) {
      ctrl._pullAlgorithm = undefined;
      ctrl._cancelAlgorithm = undefined;
      ctrl._strategySizeAlgorithm = undefined;
    }

    function readableStreamDefaultControllerGetDesiredSize(ctrl) {
      const state = ctrl._stream._state;
      if (state === 'errored') return null;
      if (state === 'closed') return 0;
      return ctrl._strategyHWM - ctrl._queueTotalSize;
    }

    function readableStreamDefaultControllerCanCloseOrEnqueue(ctrl) {
      return !ctrl._closeRequested && ctrl._stream._state === 'readable';
    }

    function readableStreamDefaultControllerShouldCallPull(ctrl) {
      const rs = ctrl._stream;
      if (!readableStreamDefaultControllerCanCloseOrEnqueue(ctrl)) return false;
      if (!ctrl._started) return false;
      if (isReadableStreamLocked(rs) && readableStreamGetNumReadRequests(rs) > 0) return true;
      const desiredSize = readableStreamDefaultControllerGetDesiredSize(ctrl);
      return desiredSize > 0;
    }

    function readableStreamDefaultControllerCallPullIfNeeded(ctrl) {
      if (!readableStreamDefaultControllerShouldCallPull(ctrl)) return;
      if (ctrl._pulling) {
        ctrl._pullAgain = true;
        return;
      }
      ctrl._pulling = true;
      const pullPromise = ctrl._pullAlgorithm();
      uponPromise(pullPromise, () => {
        ctrl._pulling = false;
        if (ctrl._pullAgain) {
          ctrl._pullAgain = false;
          readableStreamDefaultControllerCallPullIfNeeded(ctrl);
        }
      }, e => {
        readableStreamDefaultControllerError(ctrl, e);
      });
    }

    function readableStreamDefaultControllerClose(ctrl, callRealm) {
      if (!readableStreamDefaultControllerCanCloseOrEnqueue(ctrl)) return;
      const rs = ctrl._stream;
      ctrl._closeRequested = true;
      if (ctrl._queue.length === 0) {
        readableStreamDefaultControllerClearAlgorithms(ctrl);
        readableStreamClose(rs, callRealm);
      }
    }

    function readableStreamDefaultControllerEnqueue(ctrl, chunk) {
      if (!readableStreamDefaultControllerCanCloseOrEnqueue(ctrl)) return;
      const rs = ctrl._stream;
      if (isReadableStreamLocked(rs) && readableStreamGetNumReadRequests(rs) > 0) {
        readableStreamFulfillReadRequest(rs, chunk, false);
      } else {
        let chunkSize;
        try {
          chunkSize = ctrl._strategySizeAlgorithm(chunk);
        } catch (e) {
          readableStreamDefaultControllerError(ctrl, e);
          throw e;
        }
        try {
          enqueueValueWithSize(ctrl, chunk, chunkSize);
        } catch (e) {
          readableStreamDefaultControllerError(ctrl, e);
          throw e;
        }
      }
      readableStreamDefaultControllerCallPullIfNeeded(ctrl);
    }

    function readableStreamDefaultControllerError(ctrl, e) {
      const rs = ctrl._stream;
      if (rs._state !== 'readable') return;
      resetQueue(ctrl);
      readableStreamDefaultControllerClearAlgorithms(ctrl);
      readableStreamError(rs, e);
    }

    function setUpReadableStreamDefaultController(rs, ctrlObj, startAlgorithm, pullAlgorithm, cancelAlgorithm, highWaterMark, sizeAlgorithm) {
      const ctrl = {
        _obj: ctrlObj,
        _kind: 'default',
        _stream: rs,
        _queue: [],
        _queueTotalSize: 0,
        _started: false,
        _closeRequested: false,
        _pullAgain: false,
        _pulling: false,
        _strategySizeAlgorithm: sizeAlgorithm,
        _strategyHWM: highWaterMark,
        _pullAlgorithm: pullAlgorithm,
        _cancelAlgorithm: cancelAlgorithm,
        _cancelSteps(reason) {
          resetQueue(ctrl);
          const result = ctrl._cancelAlgorithm(reason);
          readableStreamDefaultControllerClearAlgorithms(ctrl);
          return result;
        },
        _pullSteps(readRequest) {
          if (ctrl._queue.length > 0) {
            const chunk = dequeueValue(ctrl);
            if (ctrl._closeRequested && ctrl._queue.length === 0) {
              readableStreamDefaultControllerClearAlgorithms(ctrl);
              readableStreamClose(rs);
            } else {
              readableStreamDefaultControllerCallPullIfNeeded(ctrl);
            }
            readRequest.chunkSteps(chunk);
          } else {
            readableStreamAddReadRequest(rs, readRequest);
            readableStreamDefaultControllerCallPullIfNeeded(ctrl);
          }
        },
        _releaseSteps() {},
      };
      _FunctionCall.call(_WeakMapSet, rsDefCtrlSlot, ctrlObj, ctrl);
      rs._controller = ctrl;

      const startResult = startAlgorithm();
      const startPromise = promiseResolvedWith(startResult);
      uponPromise(startPromise, () => {
        ctrl._started = true;
        readableStreamDefaultControllerCallPullIfNeeded(ctrl);
      }, r => {
        readableStreamDefaultControllerError(ctrl, r);
      });
      return ctrl;
    }

    function setUpReadableStreamDefaultControllerFromUnderlyingSource(rs, underlyingSource, underlyingSourceDict, highWaterMark, sizeAlgorithm) {
      const realm = rs._realm || mainRealmCtx;
      const ctrlObj = new realm.ReadableStreamDefaultController(INTERNAL);
      const startAlgorithm = underlyingSourceDict.start !== undefined
        ? () => _FunctionCall.call(underlyingSourceDict.start, underlyingSource, ctrlObj)
        : () => undefined;
      const pullAlgorithm = underlyingSourceDict.pull !== undefined
        ? () => promiseCall(underlyingSourceDict.pull, underlyingSource, [ctrlObj])
        : () => promiseResolvedWith(undefined);
      const cancelAlgorithm = underlyingSourceDict.cancel !== undefined
        ? reason => promiseCall(underlyingSourceDict.cancel, underlyingSource, [reason])
        : () => promiseResolvedWith(undefined);
      return setUpReadableStreamDefaultController(rs, ctrlObj, startAlgorithm, pullAlgorithm, cancelAlgorithm, highWaterMark, sizeAlgorithm);
    }

    // =========================================================================
    // ReadableByteStreamController & BYOB Abstract Operations (§4.7–§4.8)
    // =========================================================================

    function readableByteStreamControllerClearAlgorithms(ctrl) {
      ctrl._pullAlgorithm = undefined;
      ctrl._cancelAlgorithm = undefined;
    }

    function readableByteStreamControllerInvalidateBYOBRequest(ctrl) {
      if (ctrl._byobRequest === null) return;
      const req = getRSByobReq(ctrl._byobRequest);
      req._controller = undefined;
      req._view = null;
      ctrl._byobRequest = null;
    }

    function readableByteStreamControllerClearPendingPullIntos(ctrl) {
      readableByteStreamControllerInvalidateBYOBRequest(ctrl);
      ctrl._pendingPullIntos = [];
    }

    function readableByteStreamControllerResetQueue(ctrl) {
      ctrl._queue = [];
      ctrl._queueTotalSize = 0;
    }

    function readableByteStreamControllerGetDesiredSize(ctrl) {
      const state = ctrl._stream._state;
      if (state === 'errored') return null;
      if (state === 'closed') return 0;
      return ctrl._strategyHWM - ctrl._queueTotalSize;
    }

    function readableByteStreamControllerShouldCallPull(ctrl) {
      const rs = ctrl._stream;
      if (rs._state !== 'readable') return false;
      if (ctrl._closeRequested) return false;
      if (!ctrl._started) return false;
      if (readableStreamHasDefaultReader(rs) && readableStreamGetNumReadRequests(rs) > 0) return true;
      if (readableStreamHasBYOBReader(rs) && readableStreamGetNumReadIntoRequests(rs) > 0) return true;
      const desiredSize = readableByteStreamControllerGetDesiredSize(ctrl);
      return desiredSize > 0;
    }

    function readableByteStreamControllerCallPullIfNeeded(ctrl) {
      if (!readableByteStreamControllerShouldCallPull(ctrl)) return;
      if (ctrl._pulling) {
        ctrl._pullAgain = true;
        return;
      }
      ctrl._pulling = true;
      const pullPromise = ctrl._pullAlgorithm();
      uponPromise(pullPromise, () => {
        ctrl._pulling = false;
        if (ctrl._pullAgain) {
          ctrl._pullAgain = false;
          readableByteStreamControllerCallPullIfNeeded(ctrl);
        }
      }, e => {
        readableByteStreamControllerError(ctrl, e);
      });
    }

    function readableByteStreamControllerError(ctrl, e) {
      const rs = ctrl._stream;
      if (rs._state !== 'readable') return;
      readableByteStreamControllerClearPendingPullIntos(ctrl);
      readableByteStreamControllerResetQueue(ctrl);
      readableByteStreamControllerClearAlgorithms(ctrl);
      readableStreamError(rs, e);
    }

    function readableByteStreamControllerGetBYOBRequest(ctrl) {
      if (ctrl._byobRequest === null && ctrl._pendingPullIntos.length > 0) {
        const firstDescriptor = ctrl._pendingPullIntos[0];
        const view = new _Uint8Array(
          firstDescriptor.buffer,
          firstDescriptor.byteOffset + firstDescriptor.bytesFilled,
          firstDescriptor.byteLength - firstDescriptor.bytesFilled
        );
        const realm = ctrl._stream._realm || mainRealmCtx;
        const byobRequest = new realm.ReadableStreamBYOBRequest(INTERNAL, ctrl, view);
        ctrl._byobRequest = byobRequest;
      }
      return ctrl._byobRequest;
    }

    function readableByteStreamControllerConvertPullIntoDescriptor(desc) {
      const bytesFilled = desc.bytesFilled;
      const elementSize = desc.elementSize;
      return new desc.viewConstructor(desc.buffer, desc.byteOffset, bytesFilled / elementSize);
    }

    function readableByteStreamControllerShiftPendingPullInto(ctrl) {
      const desc = _FunctionCall.call(_ArrayShift, ctrl._pendingPullIntos);
      readableByteStreamControllerInvalidateBYOBRequest(ctrl);
      return desc;
    }

    function readableByteStreamControllerCommitPullIntoDescriptor(rs, desc) {
      let done = false;
      if (rs._state === 'closed') done = true;
      const filledView = readableByteStreamControllerConvertPullIntoDescriptor(desc);
      if (desc.readerType === 'default') {
        readableStreamFulfillReadRequest(rs, filledView, done);
      } else {
        readableStreamFulfillReadIntoRequest(rs, filledView, done);
      }
    }

    function readableByteStreamControllerHandleQueueDrain(ctrl) {
      if (ctrl._queueTotalSize === 0 && ctrl._closeRequested) {
        readableByteStreamControllerClearAlgorithms(ctrl);
        readableStreamClose(ctrl._stream);
      } else {
        readableByteStreamControllerCallPullIfNeeded(ctrl);
      }
    }

    function readableByteStreamControllerEnqueueChunkToQueue(ctrl, buffer, byteOffset, byteLength) {
      _FunctionCall.call(_ArrayPush, ctrl._queue, { buffer, byteOffset, byteLength });
      ctrl._queueTotalSize += byteLength;
    }

    function readableByteStreamControllerEnqueueClonedChunkToQueue(ctrl, buffer, byteOffset, byteLength) {
      let clonedChunk;
      try {
        clonedChunk = new _Uint8Array(buffer, byteOffset, byteLength).slice().buffer;
      } catch (e) {
        readableByteStreamControllerError(ctrl, e);
        throw e;
      }
      readableByteStreamControllerEnqueueChunkToQueue(ctrl, clonedChunk, 0, byteLength);
    }

    function readableByteStreamControllerEnqueueDetachedPullIntoToQueue(ctrl, firstDescriptor) {
      if (firstDescriptor.bytesFilled > 0) {
        readableByteStreamControllerEnqueueClonedChunkToQueue(
          ctrl, firstDescriptor.buffer, firstDescriptor.byteOffset, firstDescriptor.bytesFilled
        );
      }
      readableByteStreamControllerShiftPendingPullInto(ctrl);
    }

    function readableByteStreamControllerFillHeadPullIntoDescriptor(ctrl, size, desc) {
      readableByteStreamControllerInvalidateBYOBRequest(ctrl);
      desc.bytesFilled += size;
    }

    function readableByteStreamControllerFillPullIntoDescriptorFromQueue(ctrl, desc) {
      const maxBytesToCopy = _MathMin(ctrl._queueTotalSize, desc.byteLength - desc.bytesFilled);
      const maxBytesFilled = desc.bytesFilled + maxBytesToCopy;
      let totalBytesToCopyRemaining = maxBytesToCopy;
      let ready = false;
      const remainderBytes = maxBytesFilled % desc.elementSize;
      const maxAlignedBytes = maxBytesFilled - remainderBytes;
      if (maxAlignedBytes >= desc.minimumFill) {
        totalBytesToCopyRemaining = maxAlignedBytes - desc.bytesFilled;
        ready = true;
      }
      const queue = ctrl._queue;
      while (totalBytesToCopyRemaining > 0) {
        const headOfQueue = queue[0];
        const bytesToCopy = _MathMin(totalBytesToCopyRemaining, headOfQueue.byteLength);
        const destStart = desc.byteOffset + desc.bytesFilled;
        const dest = new _Uint8Array(desc.buffer, destStart, bytesToCopy);
        const src = new _Uint8Array(headOfQueue.buffer, headOfQueue.byteOffset, bytesToCopy);
        dest.set(src);
        if (headOfQueue.byteLength === bytesToCopy) {
          _FunctionCall.call(_ArrayShift, queue);
        } else {
          headOfQueue.byteOffset += bytesToCopy;
          headOfQueue.byteLength -= bytesToCopy;
        }
        ctrl._queueTotalSize -= bytesToCopy;
        readableByteStreamControllerFillHeadPullIntoDescriptor(ctrl, bytesToCopy, desc);
        totalBytesToCopyRemaining -= bytesToCopy;
      }
      if (!ready) {
        // Remaining bytes in queue are now 0.
      }
      return ready;
    }

    function readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(ctrl) {
      const filledPullIntos = [];
      while (ctrl._pendingPullIntos.length > 0) {
        if (ctrl._queueTotalSize === 0) break;
        const desc = ctrl._pendingPullIntos[0];
        if (readableByteStreamControllerFillPullIntoDescriptorFromQueue(ctrl, desc)) {
          readableByteStreamControllerShiftPendingPullInto(ctrl);
          _FunctionCall.call(_ArrayPush, filledPullIntos, desc);
        }
      }
      for (let i = 0; i < filledPullIntos.length; i++) {
        readableByteStreamControllerCommitPullIntoDescriptor(ctrl._stream, filledPullIntos[i]);
      }
    }

    function readableByteStreamControllerProcessReadRequestsUsingQueue(ctrl) {
      const reader = ctrl._stream._reader;
      while (reader._readRequests.length > 0) {
        if (ctrl._queueTotalSize === 0) return;
        const readRequest = _FunctionCall.call(_ArrayShift, reader._readRequests);
        readableByteStreamControllerFillReadRequestFromQueue(ctrl, readRequest);
      }
    }

    function readableByteStreamControllerFillReadRequestFromQueue(ctrl, readRequest) {
      const entry = _FunctionCall.call(_ArrayShift, ctrl._queue);
      ctrl._queueTotalSize -= entry.byteLength;
      readableByteStreamControllerHandleQueueDrain(ctrl);
      const view = new _Uint8Array(entry.buffer, entry.byteOffset, entry.byteLength);
      readRequest.chunkSteps(view);
    }

    function readableByteStreamControllerClose(ctrl) {
      const rs = ctrl._stream;
      if (ctrl._closeRequested || rs._state !== 'readable') return;
      if (ctrl._queueTotalSize > 0) {
        ctrl._closeRequested = true;
        return;
      }
      if (ctrl._pendingPullIntos.length > 0) {
        const firstPending = ctrl._pendingPullIntos[0];
        if (firstPending.bytesFilled % firstPending.elementSize !== 0) {
          const e = new _TypeError('Insufficient bytes to fill elements in the given buffer');
          readableByteStreamControllerError(ctrl, e);
          throw e;
        }
      }
      readableByteStreamControllerClearAlgorithms(ctrl);
      readableStreamClose(rs);
    }

    function readableByteStreamControllerEnqueue(ctrl, chunk) {
      const rs = ctrl._stream;
      if (ctrl._closeRequested || rs._state !== 'readable') return;
      const buffer = chunk.buffer;
      const byteOffset = chunk.byteOffset;
      const byteLength = chunk.byteLength;
      if (isDetachedBuffer(buffer)) {
        throw new _TypeError("chunk's buffer is detached and so cannot be enqueued");
      }
      const transferredBuffer = transferArrayBuffer(buffer);
      if (ctrl._pendingPullIntos.length > 0) {
        const firstPending = ctrl._pendingPullIntos[0];
        if (isDetachedBuffer(firstPending.buffer)) {
          throw new _TypeError("The BYOB request's buffer has been detached and so cannot be filled with an enqueued chunk");
        }
        readableByteStreamControllerInvalidateBYOBRequest(ctrl);
        firstPending.buffer = transferArrayBuffer(firstPending.buffer);
        if (firstPending.readerType === 'none') {
          readableByteStreamControllerEnqueueDetachedPullIntoToQueue(ctrl, firstPending);
        }
      }
      if (readableStreamHasDefaultReader(rs)) {
        readableByteStreamControllerProcessReadRequestsUsingQueue(ctrl);
        if (readableStreamGetNumReadRequests(rs) === 0) {
          readableByteStreamControllerEnqueueChunkToQueue(ctrl, transferredBuffer, byteOffset, byteLength);
        } else {
          if (ctrl._pendingPullIntos.length > 0) {
            readableByteStreamControllerShiftPendingPullInto(ctrl);
          }
          const transferredView = new _Uint8Array(transferredBuffer, byteOffset, byteLength);
          readableStreamFulfillReadRequest(rs, transferredView, false);
        }
      } else if (readableStreamHasBYOBReader(rs)) {
        readableByteStreamControllerEnqueueChunkToQueue(ctrl, transferredBuffer, byteOffset, byteLength);
        readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(ctrl);
      } else {
        readableByteStreamControllerEnqueueChunkToQueue(ctrl, transferredBuffer, byteOffset, byteLength);
      }
      readableByteStreamControllerCallPullIfNeeded(ctrl);
    }

    function readableByteStreamControllerRespondInClosedState(ctrl, firstDescriptor) {
      if (firstDescriptor.readerType === 'none') {
        readableByteStreamControllerShiftPendingPullInto(ctrl);
      }
      const rs = ctrl._stream;
      if (readableStreamHasBYOBReader(rs)) {
        while (readableStreamGetNumReadIntoRequests(rs) > 0) {
          const desc = readableByteStreamControllerShiftPendingPullInto(ctrl);
          readableByteStreamControllerCommitPullIntoDescriptor(rs, desc);
        }
      }
    }

    function readableByteStreamControllerRespondInReadableState(ctrl, bytesWritten, desc) {
      if (desc.bytesFilled + bytesWritten > desc.byteLength) {
        throw new _RangeError('bytesWritten out of range');
      }
      readableByteStreamControllerFillHeadPullIntoDescriptor(ctrl, bytesWritten, desc);
      if (desc.readerType === 'none') {
        readableByteStreamControllerEnqueueDetachedPullIntoToQueue(ctrl, desc);
        readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(ctrl);
        return;
      }
      if (desc.bytesFilled < desc.minimumFill) return;
      readableByteStreamControllerShiftPendingPullInto(ctrl);
      const remainderSize = desc.bytesFilled % desc.elementSize;
      if (remainderSize > 0) {
        const end = desc.byteOffset + desc.bytesFilled;
        readableByteStreamControllerEnqueueClonedChunkToQueue(ctrl, desc.buffer, end - remainderSize, remainderSize);
      }
      desc.bytesFilled -= remainderSize;
      readableByteStreamControllerCommitPullIntoDescriptor(ctrl._stream, desc);
      readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(ctrl);
    }

    function readableByteStreamControllerRespondInternal(ctrl, bytesWritten) {
      const firstDescriptor = ctrl._pendingPullIntos[0];
      readableByteStreamControllerInvalidateBYOBRequest(ctrl);
      const state = ctrl._stream._state;
      if (state === 'closed') {
        if (bytesWritten !== 0) {
          throw new _TypeError('bytesWritten must be 0 when calling respond() on a closed stream');
        }
        readableByteStreamControllerRespondInClosedState(ctrl, firstDescriptor);
      } else {
        if (bytesWritten === 0) {
          throw new _TypeError('bytesWritten must be greater than 0 when calling respond() on a readable stream');
        }
        if (firstDescriptor.bytesFilled + bytesWritten > firstDescriptor.byteLength) {
          throw new _RangeError('bytesWritten out of range');
        }
        firstDescriptor.buffer = transferArrayBuffer(firstDescriptor.buffer);
        readableByteStreamControllerRespondInReadableState(ctrl, bytesWritten, firstDescriptor);
      }
      readableByteStreamControllerCallPullIfNeeded(ctrl);
    }

    function readableByteStreamControllerRespond(ctrl, bytesWritten) {
      const firstDescriptor = ctrl._pendingPullIntos[0];
      const state = ctrl._stream._state;
      if (state === 'closed') {
        if (bytesWritten !== 0) {
          throw new _TypeError('bytesWritten must be 0 when calling respond() on a closed stream');
        }
      } else {
        if (bytesWritten === 0) {
          throw new _TypeError('bytesWritten must be greater than 0 when calling respond() on a readable stream');
        }
        if (firstDescriptor.bytesFilled + bytesWritten > firstDescriptor.byteLength) {
          throw new _RangeError('bytesWritten out of range');
        }
      }
      firstDescriptor.buffer = transferArrayBuffer(firstDescriptor.buffer);
      readableByteStreamControllerRespondInternal(ctrl, bytesWritten);
    }

    function readableByteStreamControllerRespondWithNewView(ctrl, view) {
      const firstDescriptor = ctrl._pendingPullIntos[0];
      const state = ctrl._stream._state;
      if (state === 'closed') {
        if (view.byteLength !== 0) {
          throw new _TypeError("The view's length must be 0 when calling respondWithNewView() on a closed stream");
        }
      } else {
        if (view.byteLength === 0) {
          throw new _TypeError("The view's length must be greater than 0 when calling respondWithNewView() on a readable stream");
        }
      }
      if (firstDescriptor.byteOffset + firstDescriptor.bytesFilled !== view.byteOffset) {
        throw new _RangeError('The region specified by view does not match byobRequest');
      }
      if (firstDescriptor.bufferByteLength !== arrayBufferByteLength(view.buffer)) {
        throw new _RangeError('The buffer of view has different capacity than byobRequest');
      }
      if (firstDescriptor.bytesFilled + view.byteLength > firstDescriptor.byteLength) {
        throw new _RangeError('The region specified by view is larger than byobRequest');
      }
      const viewByteLength = view.byteLength;
      firstDescriptor.buffer = transferArrayBuffer(view.buffer);
      readableByteStreamControllerRespondInternal(ctrl, viewByteLength);
    }

    function readableByteStreamControllerPullInto(ctrl, view, min, readIntoRequest) {
      const rs = ctrl._stream;
      const elementSize = getViewElementSize(view);
      const ctor = getViewConstructor(view);
      const minimumFill = min * elementSize;
      const byteOffset = view.byteOffset;
      const byteLength = view.byteLength;
      let buffer;
      try {
        buffer = transferArrayBuffer(view.buffer);
      } catch (e) {
        readIntoRequest.errorSteps(e);
        return;
      }
      const desc = {
        buffer,
        bufferByteLength: arrayBufferByteLength(buffer),
        byteOffset,
        byteLength,
        bytesFilled: 0,
        minimumFill,
        elementSize,
        viewConstructor: ctor,
        readerType: 'byob',
      };
      if (ctrl._pendingPullIntos.length > 0) {
        _FunctionCall.call(_ArrayPush, ctrl._pendingPullIntos, desc);
        readableStreamAddReadIntoRequest(rs, readIntoRequest);
        return;
      }
      if (rs._state === 'closed') {
        const emptyView = new ctor(desc.buffer, desc.byteOffset, 0);
        readIntoRequest.closeSteps(emptyView);
        return;
      }
      if (ctrl._queueTotalSize > 0) {
        if (readableByteStreamControllerFillPullIntoDescriptorFromQueue(ctrl, desc)) {
          const filledView = readableByteStreamControllerConvertPullIntoDescriptor(desc);
          readableByteStreamControllerHandleQueueDrain(ctrl);
          readIntoRequest.chunkSteps(filledView);
          return;
        }
        if (ctrl._closeRequested) {
          const e = new _TypeError('Insufficient bytes to fill elements in the given buffer');
          readableByteStreamControllerError(ctrl, e);
          readIntoRequest.errorSteps(e);
          return;
        }
      }
      _FunctionCall.call(_ArrayPush, ctrl._pendingPullIntos, desc);
      readableStreamAddReadIntoRequest(rs, readIntoRequest);
      readableByteStreamControllerCallPullIfNeeded(ctrl);
    }

    function readableByteStreamControllerRespondInternalFix(ctrl, bytesWritten) {
      // Called from Respond / RespondWithNewView after buffer has ALREADY been transferred.
      const firstDescriptor = ctrl._pendingPullIntos[0];
      readableByteStreamControllerInvalidateBYOBRequest(ctrl);
      const state = ctrl._stream._state;
      if (state === 'closed') {
        readableByteStreamControllerRespondInClosedState(ctrl, firstDescriptor);
      } else {
        readableByteStreamControllerRespondInReadableState(ctrl, bytesWritten, firstDescriptor);
      }
      readableByteStreamControllerCallPullIfNeeded(ctrl);
    }
    // Wire respond / respondWithNewView to use RespondInternalFix (avoid double-transfer).
    function byobRespond(ctrl, bytesWritten) {
      const firstDescriptor = ctrl._pendingPullIntos[0];
      const state = ctrl._stream._state;
      if (state === 'closed') {
        if (bytesWritten !== 0) {
          throw new _TypeError('bytesWritten must be 0 when calling respond() on a closed stream');
        }
      } else {
        if (bytesWritten === 0) {
          throw new _TypeError('bytesWritten must be greater than 0 when calling respond() on a readable stream');
        }
        if (firstDescriptor.bytesFilled + bytesWritten > firstDescriptor.byteLength) {
          throw new _RangeError('bytesWritten out of range');
        }
      }
      firstDescriptor.buffer = transferArrayBuffer(firstDescriptor.buffer);
      readableByteStreamControllerRespondInternalFix(ctrl, bytesWritten);
    }
    function byobRespondWithNewView(ctrl, view) {
      const firstDescriptor = ctrl._pendingPullIntos[0];
      const state = ctrl._stream._state;
      if (state === 'closed') {
        if (view.byteLength !== 0) {
          throw new _TypeError("The view's length must be 0 when calling respondWithNewView() on a closed stream");
        }
      } else {
        if (view.byteLength === 0) {
          throw new _TypeError("The view's length must be greater than 0 when calling respondWithNewView() on a readable stream");
        }
      }
      if (firstDescriptor.byteOffset + firstDescriptor.bytesFilled !== view.byteOffset) {
        throw new _RangeError('The region specified by view does not match byobRequest');
      }
      if (firstDescriptor.bufferByteLength !== arrayBufferByteLength(view.buffer)) {
        throw new _RangeError('The buffer of view has different capacity than byobRequest');
      }
      if (firstDescriptor.bytesFilled + view.byteLength > firstDescriptor.byteLength) {
        throw new _RangeError('The region specified by view is larger than byobRequest');
      }
      const viewByteLength = view.byteLength;
      firstDescriptor.buffer = transferArrayBuffer(view.buffer);
      readableByteStreamControllerRespondInternalFix(ctrl, viewByteLength);
    }

    function setUpReadableByteStreamController(rs, ctrlObj, startAlgorithm, pullAlgorithm, cancelAlgorithm, highWaterMark, autoAllocateChunkSize) {
      const ctrl = {
        _obj: ctrlObj,
        _kind: 'byte',
        _stream: rs,
        _pullAgain: false,
        _pulling: false,
        _byobRequest: null,
        _queue: [],
        _queueTotalSize: 0,
        _closeRequested: false,
        _started: false,
        _strategyHWM: highWaterMark,
        _pullAlgorithm: pullAlgorithm,
        _cancelAlgorithm: cancelAlgorithm,
        _autoAllocateChunkSize: autoAllocateChunkSize,
        _pendingPullIntos: [],
        _cancelSteps(reason) {
          readableByteStreamControllerClearPendingPullIntos(ctrl);
          readableByteStreamControllerResetQueue(ctrl);
          const result = ctrl._cancelAlgorithm(reason);
          readableByteStreamControllerClearAlgorithms(ctrl);
          return result;
        },
        _pullSteps(readRequest) {
          if (ctrl._queueTotalSize > 0) {
            readableByteStreamControllerFillReadRequestFromQueue(ctrl, readRequest);
            return;
          }
          const autoAllocateChunkSize = ctrl._autoAllocateChunkSize;
          if (autoAllocateChunkSize !== undefined) {
            let buffer;
            try {
              buffer = new _ArrayBuffer(autoAllocateChunkSize);
            } catch (e) {
              readRequest.errorSteps(e);
              return;
            }
            const desc = {
              buffer,
              bufferByteLength: autoAllocateChunkSize,
              byteOffset: 0,
              byteLength: autoAllocateChunkSize,
              bytesFilled: 0,
              minimumFill: 1,
              elementSize: 1,
              viewConstructor: _Uint8Array,
              readerType: 'default',
            };
            _FunctionCall.call(_ArrayPush, ctrl._pendingPullIntos, desc);
          }
          readableStreamAddReadRequest(rs, readRequest);
          readableByteStreamControllerCallPullIfNeeded(ctrl);
        },
        _releaseSteps() {
          if (ctrl._pendingPullIntos.length > 0) {
            const firstPending = ctrl._pendingPullIntos[0];
            firstPending.readerType = 'none';
            ctrl._pendingPullIntos = [firstPending];
          }
        },
      };
      _FunctionCall.call(_WeakMapSet, rsByteCtrlSlot, ctrlObj, ctrl);
      rs._controller = ctrl;

      const startResult = startAlgorithm();
      const startPromise = promiseResolvedWith(startResult);
      uponPromise(startPromise, () => {
        ctrl._started = true;
        readableByteStreamControllerCallPullIfNeeded(ctrl);
      }, r => {
        readableByteStreamControllerError(ctrl, r);
      });
      return ctrl;
    }

    function setUpReadableByteStreamControllerFromUnderlyingSource(rs, underlyingSource, underlyingSourceDict, highWaterMark) {
      const realm = rs._realm || mainRealmCtx;
      const ctrlObj = new realm.ReadableByteStreamController(INTERNAL);
      const startAlgorithm = underlyingSourceDict.start !== undefined
        ? () => _FunctionCall.call(underlyingSourceDict.start, underlyingSource, ctrlObj)
        : () => undefined;
      const pullAlgorithm = underlyingSourceDict.pull !== undefined
        ? () => promiseCall(underlyingSourceDict.pull, underlyingSource, [ctrlObj])
        : () => promiseResolvedWith(undefined);
      const cancelAlgorithm = underlyingSourceDict.cancel !== undefined
        ? reason => promiseCall(underlyingSourceDict.cancel, underlyingSource, [reason])
        : () => promiseResolvedWith(undefined);
      let autoAllocateChunkSize = underlyingSourceDict.autoAllocateChunkSize;
      if (autoAllocateChunkSize === 0) {
        throw new _TypeError('autoAllocateChunkSize must be greater than 0');
      }
      return setUpReadableByteStreamController(rs, ctrlObj, startAlgorithm, pullAlgorithm, cancelAlgorithm, highWaterMark, autoAllocateChunkSize);
    }

    // =========================================================================
    // ReadableStream Tee (§4.3.8)
    // =========================================================================

    function readableStreamDefaultTee(rs, cloneForBranch2) {
      const reader = acquireReadableStreamDefaultReader(rs);
      let reading = false;
      let readAgain = false;
      let canceled1 = false;
      let canceled2 = false;
      let reason1;
      let reason2;
      let branch1Ctrl, branch2Ctrl;
      const cancelCap = newPromiseCapability();

      function pullAlgorithm() {
        if (reading) {
          readAgain = true;
          return promiseResolvedWith(undefined);
        }
        reading = true;
        const readRequest = {
          chunkSteps(value) {
            enqueueMicrotask(() => {
              readAgain = false;
              let value1 = value;
              let value2 = value;
              if (!canceled2 && cloneForBranch2) {
                try {
                  value2 = typeof structuredClone === 'function' ? structuredClone(value) : value;
                } catch (e) {
                  readableStreamDefaultControllerError(branch1Ctrl, e);
                  readableStreamDefaultControllerError(branch2Ctrl, e);
                  cancelCap.resolve(readableStreamCancel(rs, e));
                  return;
                }
              }
              if (!canceled1) readableStreamDefaultControllerEnqueue(branch1Ctrl, value1);
              if (!canceled2) readableStreamDefaultControllerEnqueue(branch2Ctrl, value2);
              reading = false;
              if (readAgain) pullAlgorithm();
            });
          },
          closeSteps() {
            reading = false;
            if (!canceled1) readableStreamDefaultControllerClose(branch1Ctrl);
            if (!canceled2) readableStreamDefaultControllerClose(branch2Ctrl);
            if (!canceled1 || !canceled2) cancelCap.resolve(undefined);
          },
          errorSteps() {
            reading = false;
          },
        };
        readableStreamDefaultReaderRead(reader, readRequest);
        return promiseResolvedWith(undefined);
      }

      function cancel1Algorithm(reason) {
        canceled1 = true;
        reason1 = reason;
        if (canceled2) {
          cancelCap.resolve(readableStreamCancel(rs, [reason1, reason2]));
        }
        return cancelCap.promise;
      }

      function cancel2Algorithm(reason) {
        canceled2 = true;
        reason2 = reason;
        if (canceled1) {
          cancelCap.resolve(readableStreamCancel(rs, [reason1, reason2]));
        }
        return cancelCap.promise;
      }

      const realm = rs._realm || mainRealmCtx;
      const b1 = new realm.ReadableStream(INTERNAL);
      const b1rs = getRS(b1);
      branch1Ctrl = setUpReadableStreamDefaultController(
        b1rs, new realm.ReadableStreamDefaultController(INTERNAL),
        () => undefined, pullAlgorithm, cancel1Algorithm, 1, () => 1
      );
      const b2 = new realm.ReadableStream(INTERNAL);
      const b2rs = getRS(b2);
      branch2Ctrl = setUpReadableStreamDefaultController(
        b2rs, new realm.ReadableStreamDefaultController(INTERNAL),
        () => undefined, pullAlgorithm, cancel2Algorithm, 1, () => 1
      );

      uponRejection(reader._closedPromiseCap.promise, r => {
        readableStreamDefaultControllerError(branch1Ctrl, r);
        readableStreamDefaultControllerError(branch2Ctrl, r);
        if (!canceled1 || !canceled2) cancelCap.resolve(undefined);
      });

      return [b1, b2];
    }

    function readableByteStreamTee(rs) {
      let reader = acquireReadableStreamDefaultReader(rs);
      let reading = false;
      let readAgainForBranch1 = false;
      let readAgainForBranch2 = false;
      let canceled1 = false;
      let canceled2 = false;
      let reason1;
      let reason2;
      let branch1Ctrl, branch2Ctrl;
      const cancelCap = newPromiseCapability();

      function forwardReaderError(thisReader) {
        uponRejection(thisReader._closedPromiseCap.promise, r => {
          if (thisReader !== reader) return;
          readableByteStreamControllerError(branch1Ctrl, r);
          readableByteStreamControllerError(branch2Ctrl, r);
          if (!canceled1 || !canceled2) cancelCap.resolve(undefined);
        });
      }

      function pullWithDefaultReader() {
        if (reader._kind === 'byob') {
          readableStreamBYOBReaderRelease(reader);
          reader = acquireReadableStreamDefaultReader(rs);
          forwardReaderError(reader);
        }
        const readRequest = {
          chunkSteps(chunk) {
            enqueueMicrotask(() => {
              readAgainForBranch1 = false;
              readAgainForBranch2 = false;
              let chunk1 = chunk;
              let chunk2 = chunk;
              if (!canceled1 && !canceled2) {
                try {
                  chunk2 = cloneAsUint8Array(chunk);
                } catch (e) {
                  readableByteStreamControllerError(branch1Ctrl, e);
                  readableByteStreamControllerError(branch2Ctrl, e);
                  cancelCap.resolve(readableStreamCancel(rs, e));
                  return;
                }
              }
              if (!canceled1) readableByteStreamControllerEnqueue(branch1Ctrl, chunk1);
              if (!canceled2) readableByteStreamControllerEnqueue(branch2Ctrl, chunk2);
              reading = false;
              if (readAgainForBranch1) pull1Algorithm();
              else if (readAgainForBranch2) pull2Algorithm();
            });
          },
          closeSteps() {
            reading = false;
            if (!canceled1) readableByteStreamControllerClose(branch1Ctrl);
            if (!canceled2) readableByteStreamControllerClose(branch2Ctrl);
            if (branch1Ctrl._pendingPullIntos.length > 0) byobRespond(branch1Ctrl, 0);
            if (branch2Ctrl._pendingPullIntos.length > 0) byobRespond(branch2Ctrl, 0);
            if (!canceled1 || !canceled2) cancelCap.resolve(undefined);
          },
          errorSteps() {
            reading = false;
          },
        };
        readableStreamDefaultReaderRead(reader, readRequest);
      }

      function pullWithBYOBReader(view, forBranch2) {
        if (reader._kind === 'default') {
          readableStreamDefaultReaderRelease(reader);
          reader = acquireReadableStreamBYOBReader(rs);
          forwardReaderError(reader);
        }
        const byobBranch = forBranch2 ? branch2Ctrl : branch1Ctrl;
        const otherBranch = forBranch2 ? branch1Ctrl : branch2Ctrl;
        const readIntoRequest = {
          chunkSteps(chunk) {
            enqueueMicrotask(() => {
              readAgainForBranch1 = false;
              readAgainForBranch2 = false;
              const byobCanceled = forBranch2 ? canceled2 : canceled1;
              const otherCanceled = forBranch2 ? canceled1 : canceled2;
              if (!otherCanceled) {
                let clonedChunk;
                try {
                  clonedChunk = cloneAsUint8Array(chunk);
                } catch (e) {
                  readableByteStreamControllerError(byobBranch, e);
                  readableByteStreamControllerError(otherBranch, e);
                  cancelCap.resolve(readableStreamCancel(rs, e));
                  return;
                }
                if (!byobCanceled) byobRespondWithNewView(byobBranch, chunk);
                readableByteStreamControllerEnqueue(otherBranch, clonedChunk);
              } else if (!byobCanceled) {
                byobRespondWithNewView(byobBranch, chunk);
              }
              reading = false;
              if (readAgainForBranch1) pull1Algorithm();
              else if (readAgainForBranch2) pull2Algorithm();
            });
          },
          closeSteps(chunk) {
            reading = false;
            const byobCanceled = forBranch2 ? canceled2 : canceled1;
            const otherCanceled = forBranch2 ? canceled1 : canceled2;
            if (!byobCanceled) readableByteStreamControllerClose(byobBranch);
            if (!otherCanceled) readableByteStreamControllerClose(otherBranch);
            if (chunk !== undefined) {
              if (!byobCanceled) byobRespondWithNewView(byobBranch, chunk);
              if (!otherCanceled && otherBranch._pendingPullIntos.length > 0) byobRespond(otherBranch, 0);
            }
            if (!byobCanceled || !otherCanceled) cancelCap.resolve(undefined);
          },
          errorSteps() {
            reading = false;
          },
        };
        rs._disturbed = true;
        if (rs._state === 'errored') {
          readIntoRequest.errorSteps(rs._storedError);
        } else {
          readableByteStreamControllerPullInto(rs._controller, view, 1, readIntoRequest);
        }
      }

      function pull1Algorithm() {
        if (reading) { readAgainForBranch1 = true; return promiseResolvedWith(undefined); }
        reading = true;
        const byobRequest = readableByteStreamControllerGetBYOBRequest(branch1Ctrl);
        if (byobRequest === null) pullWithDefaultReader();
        else pullWithBYOBReader(getRSByobReq(byobRequest)._view, false);
        return promiseResolvedWith(undefined);
      }

      function pull2Algorithm() {
        if (reading) { readAgainForBranch2 = true; return promiseResolvedWith(undefined); }
        reading = true;
        const byobRequest = readableByteStreamControllerGetBYOBRequest(branch2Ctrl);
        if (byobRequest === null) pullWithDefaultReader();
        else pullWithBYOBReader(getRSByobReq(byobRequest)._view, true);
        return promiseResolvedWith(undefined);
      }

      function cancel1Algorithm(reason) {
        canceled1 = true;
        reason1 = reason;
        if (canceled2) cancelCap.resolve(readableStreamCancel(rs, [reason1, reason2]));
        return cancelCap.promise;
      }

      function cancel2Algorithm(reason) {
        canceled2 = true;
        reason2 = reason;
        if (canceled1) cancelCap.resolve(readableStreamCancel(rs, [reason1, reason2]));
        return cancelCap.promise;
      }

      const realm = rs._realm || mainRealmCtx;
      const b1 = new realm.ReadableStream(INTERNAL);
      const b1rs = getRS(b1);
      branch1Ctrl = setUpReadableByteStreamController(
        b1rs, new realm.ReadableByteStreamController(INTERNAL),
        () => undefined, pull1Algorithm, cancel1Algorithm, 0, undefined
      );
      const b2 = new realm.ReadableStream(INTERNAL);
      const b2rs = getRS(b2);
      branch2Ctrl = setUpReadableByteStreamController(
        b2rs, new realm.ReadableByteStreamController(INTERNAL),
        () => undefined, pull2Algorithm, cancel2Algorithm, 0, undefined
      );

      forwardReaderError(reader);
      return [b1, b2];
    }

    // =========================================================================
    // ReadableStreamPipeTo (§4.3.7)
    // =========================================================================

    function readableStreamPipeTo(source, dest, preventClose, preventAbort, preventCancel, signal) {
      const reader = acquireReadableStreamDefaultReader(source);
      const writer = acquireWritableStreamDefaultWriter(dest);
      source._disturbed = true;

      let shuttingDown = false;
      let currentWrite = promiseResolvedWith(undefined);
      const promiseCap = newPromiseCapability();

      let abortAlgorithm;
      if (signal !== undefined) {
        abortAlgorithm = () => {
          const DOMExc = getDOMException();
          const error = signal.reason !== undefined ? signal.reason : new DOMExc('Aborted', 'AbortError');
          const actions = [];
          if (!preventAbort) {
            _FunctionCall.call(_ArrayPush, actions, () => {
              if (dest._state === 'writable') return writableStreamAbort(dest, error);
              return promiseResolvedWith(undefined);
            });
          }
          if (!preventCancel) {
            _FunctionCall.call(_ArrayPush, actions, () => {
              if (source._state === 'readable') return readableStreamCancel(source, error);
              return promiseResolvedWith(undefined);
            });
          }
          shutdownWithAction(() => {
            const ps = [];
            for (let i = 0; i < actions.length; i++) _FunctionCall.call(_ArrayPush, ps, actions[i]());
            return promiseAll(ps);
          }, true, error);
        };
        if (signal.aborted) {
          abortAlgorithm();
          return promiseCap.promise;
        }
        signal.addEventListener('abort', abortAlgorithm, { once: true });
      }

      function isOrBecomesErrored(stream, promise, action) {
        if (stream._state === 'errored') {
          action(stream._storedError);
        } else {
          uponRejection(promise, action);
        }
      }

      function isOrBecomesClosed(stream, promise, action) {
        if (stream._state === 'closed') {
          action();
        } else {
          uponFulfillment(promise, action);
        }
      }

      function waitForWritesToFinish() {
        const oldCurrentWrite = currentWrite;
        return transformPromiseWith(currentWrite, () => {
          if (oldCurrentWrite !== currentWrite) return waitForWritesToFinish();
          return undefined;
        }, () => {
          if (oldCurrentWrite !== currentWrite) return waitForWritesToFinish();
          return undefined;
        });
      }

      function shutdownWithAction(action, originalIsError, originalError) {
        if (shuttingDown) return;
        shuttingDown = true;
        if (dest._state === 'writable' && !writableStreamCloseQueuedOrInFlight(dest)) {
          uponFulfillment(waitForWritesToFinish(), doTheRest);
        } else {
          doTheRest();
        }
        function doTheRest() {
          const p = action();
          uponPromise(p, () => finalize(originalIsError, originalError), newError => finalize(true, newError));
        }
      }

      function shutdown(isError, error) {
        if (shuttingDown) return;
        shuttingDown = true;
        if (dest._state === 'writable' && !writableStreamCloseQueuedOrInFlight(dest)) {
          uponFulfillment(waitForWritesToFinish(), () => finalize(isError, error));
        } else {
          finalize(isError, error);
        }
      }

      function finalize(isError, error) {
        writableStreamDefaultWriterRelease(writer);
        readableStreamDefaultReaderRelease(reader);
        if (signal !== undefined && abortAlgorithm) {
          signal.removeEventListener('abort', abortAlgorithm);
        }
        if (isError) promiseCap.reject(error);
        else promiseCap.resolve(undefined);
      }

      function pipeLoop() {
        return new _Promise((resolve, reject) => {
          function next(done) {
            if (done) resolve(undefined);
            else uponPromise(pipeStep(), next, reject);
          }
          next(false);
        });
      }

      function pipeStep() {
        if (shuttingDown) return promiseResolvedWith(true);
        return transformPromiseWith(writer._readyPromiseCap.promise, () => {
          if (shuttingDown) return true;
          return new _Promise((resolve, reject) => {
            readableStreamDefaultReaderRead(reader, {
              chunkSteps(chunk) {
                const writeStart = newPromiseCapability();
                currentWrite = transformPromiseWith(promiseResolvedWith(undefined), () => {
                  if (writer._stream === undefined) {
                    writeStart.resolve(true);
                    return undefined;
                  }
                  const w = writableStreamDefaultWriterWrite(writer, chunk);
                  writeStart.resolve(false);
                  return w;
                });
                setPromiseIsHandledToTrue(currentWrite);
                uponFulfillment(writeStart.promise, resolve);
              },
              closeSteps() { resolve(true); },
              errorSteps: reject,
            });
          });
        });
      }

      // Error & close propagation setup (spec order matters!)
      isOrBecomesErrored(source, reader._closedPromiseCap.promise, storedError => {
        if (!preventAbort) shutdownWithAction(() => writableStreamAbort(dest, storedError), true, storedError);
        else shutdown(true, storedError);
      });

      isOrBecomesErrored(dest, writer._closedPromiseCap.promise, storedError => {
        if (!preventCancel) shutdownWithAction(() => readableStreamCancel(source, storedError), true, storedError);
        else shutdown(true, storedError);
      });

      isOrBecomesClosed(source, reader._closedPromiseCap.promise, () => {
        if (!preventClose) shutdownWithAction(() => writableStreamDefaultWriterCloseWithErrorPropagation(writer), false, undefined);
        else shutdown(false, undefined);
      });

      if (writableStreamCloseQueuedOrInFlight(dest) || dest._state === 'closed') {
        const destClosed = new _TypeError('The destination writable stream closed before all data could be piped to it');
        if (!preventCancel) shutdownWithAction(() => readableStreamCancel(source, destClosed), true, destClosed);
        else shutdown(true, destClosed);
      }

      setPromiseIsHandledToTrue(pipeLoop());
      return promiseCap.promise;
    }

    // =========================================================================
    // WritableStream Abstract Operations (§5.3)
    // =========================================================================

    function initializeWritableStream(stream, realm) {
      const state = {
        _stream: stream,
        _state: 'writable',
        _storedError: undefined,
        _writer: undefined,
        _controller: undefined,
        _inFlightWriteRequest: undefined,
        _closeRequest: undefined,
        _inFlightCloseRequest: undefined,
        _pendingAbortRequest: undefined,
        _writeRequests: [],
        _backpressure: false,
        _realm: realm || mainRealmCtx,
      };
      _FunctionCall.call(_WeakMapSet, wsSlot, stream, state);
      return state;
    }

    function isWritableStreamLocked(ws) {
      return ws._writer !== undefined;
    }

    function writableStreamCloseQueuedOrInFlight(ws) {
      return ws._closeRequest !== undefined || ws._inFlightCloseRequest !== undefined;
    }

    function writableStreamHasOperationMarkedInFlight(ws) {
      return ws._inFlightWriteRequest !== undefined || ws._inFlightCloseRequest !== undefined;
    }

    function writableStreamMarkCloseRequestInFlight(ws) {
      ws._inFlightCloseRequest = ws._closeRequest;
      ws._closeRequest = undefined;
    }

    function writableStreamMarkFirstWriteRequestInFlight(ws) {
      ws._inFlightWriteRequest = _FunctionCall.call(_ArrayShift, ws._writeRequests);
    }

    function writableStreamAddWriteRequest(ws) {
      const cap = newPromiseCapability();
      _FunctionCall.call(_ArrayPush, ws._writeRequests, cap);
      return cap.promise;
    }

    function writableStreamRejectCloseAndClosedPromiseIfNeeded(ws) {
      if (ws._closeRequest !== undefined) {
        ws._closeRequest.reject(ws._storedError);
        ws._closeRequest = undefined;
      }
      const writer = ws._writer;
      if (writer !== undefined) {
        writer._closedPromiseCap.reject(ws._storedError);
        setPromiseIsHandledToTrue(writer._closedPromiseCap.promise);
      }
    }

    function writableStreamFinishErroring(ws) {
      ws._state = 'errored';
      ws._controller._errorSteps();
      const storedError = ws._storedError;
      const writeRequests = ws._writeRequests;
      ws._writeRequests = [];
      for (let i = 0; i < writeRequests.length; i++) {
        writeRequests[i].reject(storedError);
      }
      if (ws._pendingAbortRequest === undefined) {
        writableStreamRejectCloseAndClosedPromiseIfNeeded(ws);
        return;
      }
      const abortRequest = ws._pendingAbortRequest;
      ws._pendingAbortRequest = undefined;
      if (abortRequest.wasAlreadyErroring) {
        abortRequest.cap.reject(storedError);
        writableStreamRejectCloseAndClosedPromiseIfNeeded(ws);
        return;
      }
      const promise = ws._controller._abortSteps(abortRequest.reason);
      uponPromise(promise, () => {
        abortRequest.cap.resolve(undefined);
        writableStreamRejectCloseAndClosedPromiseIfNeeded(ws);
      }, reason => {
        abortRequest.cap.reject(reason);
        writableStreamRejectCloseAndClosedPromiseIfNeeded(ws);
      });
    }

    function writableStreamStartErroring(ws, reason) {
      const controller = ws._controller;
      ws._state = 'erroring';
      ws._storedError = reason;
      const writer = ws._writer;
      if (writer !== undefined) {
        writableStreamDefaultWriterEnsureReadyPromiseRejected(writer, reason);
      }
      if (!writableStreamHasOperationMarkedInFlight(ws) && controller._started) {
        writableStreamFinishErroring(ws);
      }
    }

    function writableStreamDealWithRejection(ws, error) {
      const state = ws._state;
      if (state === 'writable') {
        writableStreamStartErroring(ws, error);
        return;
      }
      writableStreamFinishErroring(ws);
    }

    function writableStreamFinishInFlightWrite(ws) {
      ws._inFlightWriteRequest.resolve(undefined);
      ws._inFlightWriteRequest = undefined;
    }

    function writableStreamFinishInFlightWriteWithError(ws, error) {
      ws._inFlightWriteRequest.reject(error);
      ws._inFlightWriteRequest = undefined;
      writableStreamDealWithRejection(ws, error);
    }

    function writableStreamFinishInFlightClose(ws) {
      ws._inFlightCloseRequest.resolve(undefined);
      ws._inFlightCloseRequest = undefined;
      const state = ws._state;
      if (state === 'erroring') {
        ws._storedError = undefined;
        if (ws._pendingAbortRequest !== undefined) {
          ws._pendingAbortRequest.cap.resolve(undefined);
          ws._pendingAbortRequest = undefined;
        }
      }
      ws._state = 'closed';
      const writer = ws._writer;
      if (writer !== undefined) {
        writer._closedPromiseCap.resolve(undefined);
      }
    }

    function writableStreamFinishInFlightCloseWithError(ws, error) {
      ws._inFlightCloseRequest.reject(error);
      ws._inFlightCloseRequest = undefined;
      if (ws._pendingAbortRequest !== undefined) {
        ws._pendingAbortRequest.cap.reject(error);
        ws._pendingAbortRequest = undefined;
      }
      writableStreamDealWithRejection(ws, error);
    }

    function writableStreamUpdateBackpressure(ws, backpressure) {
      const writer = ws._writer;
      if (writer !== undefined && backpressure !== ws._backpressure) {
        if (backpressure) {
          writer._readyPromiseCap = newPromiseCapability();
        } else {
          writer._readyPromiseCap.resolve(undefined);
        }
      }
      ws._backpressure = backpressure;
    }

    function writableStreamAbort(ws, reason) {
      if (ws._state === 'closed' || ws._state === 'errored') {
        return promiseResolvedWith(undefined);
      }
      ws._controller._abortController.abort(reason);
      const state = ws._state;
      if (state === 'closed' || state === 'errored') {
        return promiseResolvedWith(undefined);
      }
      if (ws._pendingAbortRequest !== undefined) {
        return ws._pendingAbortRequest.cap.promise;
      }
      let wasAlreadyErroring = false;
      if (state === 'erroring') {
        wasAlreadyErroring = true;
        reason = undefined;
      }
      const cap = newPromiseCapability();
      ws._pendingAbortRequest = { cap, reason, wasAlreadyErroring };
      if (!wasAlreadyErroring) {
        writableStreamStartErroring(ws, reason);
      }
      return cap.promise;
    }

    function writableStreamClose(ws) {
      const state = ws._state;
      if (state === 'closed' || state === 'errored') {
        return promiseRejectedWith(new _TypeError('Cannot close a closed or errored WritableStream'));
      }
      if (writableStreamCloseQueuedOrInFlight(ws)) {
        return promiseRejectedWith(new _TypeError('WritableStream is already closing'));
      }
      const cap = newPromiseCapability();
      ws._closeRequest = cap;
      const writer = ws._writer;
      if (writer !== undefined && ws._backpressure && state === 'writable') {
        writer._readyPromiseCap.resolve(undefined);
      }
      writableStreamDefaultControllerClose(ws._controller);
      return cap.promise;
    }

    // =========================================================================
    // WritableStreamDefaultWriter Abstract Operations (§5.4)
    // =========================================================================

    function writableStreamDefaultWriterEnsureReadyPromiseRejected(writer, error) {
      if (writer._readyPromiseState === 'pending') {
        writer._readyPromiseCap.reject(error);
      } else {
        writer._readyPromiseCap = newPromiseCapability();
        writer._readyPromiseCap.reject(error);
      }
      writer._readyPromiseState = 'rejected';
      setPromiseIsHandledToTrue(writer._readyPromiseCap.promise);
    }

    function writableStreamDefaultWriterEnsureClosedPromiseRejected(writer, error) {
      if (writer._closedPromiseState === 'pending') {
        writer._closedPromiseCap.reject(error);
      } else {
        writer._closedPromiseCap = newPromiseCapability();
        writer._closedPromiseCap.reject(error);
      }
      writer._closedPromiseState = 'rejected';
      setPromiseIsHandledToTrue(writer._closedPromiseCap.promise);
    }

    // Wrap capability tracking so we know if ready/closed promises are still pending.
    function makeTrackedCap() {
      const cap = newPromiseCapability();
      const tracked = {
        promise: cap.promise,
        state: 'pending',
        resolve(v) {
          if (tracked.state === 'pending') { tracked.state = 'fulfilled'; cap.resolve(v); }
        },
        reject(e) {
          if (tracked.state === 'pending') { tracked.state = 'rejected'; cap.reject(e); }
        },
      };
      return tracked;
    }

    function initializeWritableStreamDefaultWriter(writerObj, ws) {
      if (isWritableStreamLocked(ws)) {
        throw new _TypeError('WritableStream is already locked to a writer');
      }
      const readyCap = makeTrackedCap();
      const closedCap = makeTrackedCap();
      const writer = {
        _obj: writerObj,
        _stream: ws,
        _readyPromiseCap: readyCap,
        _closedPromiseCap: closedCap,
      };
      ws._writer = writer;
      const state = ws._state;
      if (state === 'writable') {
        if (!writableStreamCloseQueuedOrInFlight(ws) && ws._backpressure) {
          // leave readyCap pending
        } else {
          readyCap.resolve(undefined);
        }
      } else if (state === 'erroring') {
        readyCap.reject(ws._storedError);
        setPromiseIsHandledToTrue(readyCap.promise);
      } else if (state === 'closed') {
        readyCap.resolve(undefined);
        closedCap.resolve(undefined);
      } else {
        const storedError = ws._storedError;
        readyCap.reject(storedError);
        setPromiseIsHandledToTrue(readyCap.promise);
        closedCap.reject(storedError);
        setPromiseIsHandledToTrue(closedCap.promise);
      }
      _FunctionCall.call(_WeakMapSet, wsWriterSlot, writerObj, writer);
      return writer;
    }

    function acquireWritableStreamDefaultWriter(ws) {
      const realm = ws._realm || mainRealmCtx;
      const w = new realm.WritableStreamDefaultWriter(INTERNAL, ws);
      return getWSWriter(w);
    }

    function ensureReadyRejected(writer, error) {
      if (writer._readyPromiseCap.state === 'pending') {
        writer._readyPromiseCap.reject(error);
      } else {
        writer._readyPromiseCap = makeTrackedCap();
        writer._readyPromiseCap.reject(error);
      }
      setPromiseIsHandledToTrue(writer._readyPromiseCap.promise);
    }

    function ensureClosedRejected(writer, error) {
      if (writer._closedPromiseCap.state === 'pending') {
        writer._closedPromiseCap.reject(error);
      } else {
        writer._closedPromiseCap = makeTrackedCap();
        writer._closedPromiseCap.reject(error);
      }
      setPromiseIsHandledToTrue(writer._closedPromiseCap.promise);
    }

    // Override backpressure ready-promise creation to use makeTrackedCap
    writableStreamUpdateBackpressure = function (ws, backpressure) {
      const writer = ws._writer;
      if (writer !== undefined && backpressure !== ws._backpressure) {
        if (backpressure) {
          writer._readyPromiseCap = makeTrackedCap();
        } else {
          writer._readyPromiseCap.resolve(undefined);
        }
      }
      ws._backpressure = backpressure;
    };
    writableStreamDefaultWriterEnsureReadyPromiseRejected = ensureReadyRejected;

    function writableStreamDefaultWriterGetDesiredSize(writer) {
      const ws = writer._stream;
      const state = ws._state;
      if (state === 'errored' || state === 'erroring') return null;
      if (state === 'closed') return 0;
      return writableStreamDefaultControllerGetDesiredSize(ws._controller);
    }

    function writableStreamDefaultWriterRelease(writer) {
      const ws = writer._stream;
      const releasedError = new _TypeError('Writer lock was released');
      ensureReadyRejected(writer, releasedError);
      ensureClosedRejected(writer, releasedError);
      ws._writer = undefined;
      writer._stream = undefined;
    }

    function writableStreamDefaultWriterAbort(writer, reason) {
      return writableStreamAbort(writer._stream, reason);
    }

    function writableStreamDefaultWriterClose(writer) {
      return writableStreamClose(writer._stream);
    }

    function writableStreamDefaultWriterCloseWithErrorPropagation(writer) {
      const ws = writer._stream;
      const state = ws._state;
      if (writableStreamCloseQueuedOrInFlight(ws) || state === 'closed') {
        return promiseResolvedWith(undefined);
      }
      if (state === 'errored') {
        return promiseRejectedWith(ws._storedError);
      }
      return writableStreamDefaultWriterClose(writer);
    }

    function writableStreamDefaultWriterWrite(writer, chunk) {
      const ws = writer._stream;
      const ctrl = ws._controller;
      const chunkSize = writableStreamDefaultControllerGetChunkSize(ctrl, chunk);
      if (ws !== writer._stream) {
        return promiseRejectedWith(new _TypeError('Writer lock was released during chunk size calculation'));
      }
      const state = ws._state;
      if (state === 'errored') return promiseRejectedWith(ws._storedError);
      if (writableStreamCloseQueuedOrInFlight(ws) || state === 'closed') {
        return promiseRejectedWith(new _TypeError('Cannot write to a closing or closed WritableStream'));
      }
      if (state === 'erroring') return promiseRejectedWith(ws._storedError);
      const promise = writableStreamAddWriteRequest(ws);
      writableStreamDefaultControllerWrite(ctrl, chunk, chunkSize);
      return promise;
    }

    // =========================================================================
    // WritableStreamDefaultController Abstract Operations (§5.5)
    // =========================================================================

    const CLOSE_SENTINEL = Symbol('close-sentinel');

    function writableStreamDefaultControllerClearAlgorithms(ctrl) {
      ctrl._writeAlgorithm = undefined;
      ctrl._closeAlgorithm = undefined;
      ctrl._abortAlgorithm = undefined;
      ctrl._strategySizeAlgorithm = undefined;
    }

    function writableStreamDefaultControllerGetDesiredSize(ctrl) {
      return ctrl._strategyHWM - ctrl._queueTotalSize;
    }

    function writableStreamDefaultControllerGetBackpressure(ctrl) {
      return writableStreamDefaultControllerGetDesiredSize(ctrl) <= 0;
    }

    function writableStreamDefaultControllerGetChunkSize(ctrl, chunk) {
      if (!ctrl._strategySizeAlgorithm) return 1;
      try {
        return ctrl._strategySizeAlgorithm(chunk);
      } catch (e) {
        writableStreamDefaultControllerErrorIfNeeded(ctrl, e);
        return 1;
      }
    }

    function writableStreamDefaultControllerError(ctrl, error) {
      const ws = ctrl._stream;
      writableStreamDefaultControllerClearAlgorithms(ctrl);
      writableStreamStartErroring(ws, error);
    }

    function writableStreamDefaultControllerErrorIfNeeded(ctrl, error) {
      if (ctrl._stream._state === 'writable') {
        writableStreamDefaultControllerError(ctrl, error);
      }
    }

    function writableStreamDefaultControllerProcessClose(ctrl) {
      const ws = ctrl._stream;
      writableStreamMarkCloseRequestInFlight(ws);
      dequeueValue(ctrl);
      const sinkClosePromise = ctrl._closeAlgorithm();
      writableStreamDefaultControllerClearAlgorithms(ctrl);
      uponPromise(sinkClosePromise, () => {
        writableStreamFinishInFlightClose(ws);
      }, reason => {
        writableStreamFinishInFlightCloseWithError(ws, reason);
      });
    }

    function writableStreamDefaultControllerProcessWrite(ctrl, chunk) {
      const ws = ctrl._stream;
      writableStreamMarkFirstWriteRequestInFlight(ws);
      const sinkWritePromise = ctrl._writeAlgorithm(chunk);
      uponPromise(sinkWritePromise, () => {
        writableStreamFinishInFlightWrite(ws);
        const state = ws._state;
        dequeueValue(ctrl);
        if (!writableStreamCloseQueuedOrInFlight(ws) && state === 'writable') {
          const backpressure = writableStreamDefaultControllerGetBackpressure(ctrl);
          writableStreamUpdateBackpressure(ws, backpressure);
        }
        writableStreamDefaultControllerAdvanceQueueIfNeeded(ctrl);
      }, reason => {
        if (ws._state === 'writable') {
          writableStreamDefaultControllerClearAlgorithms(ctrl);
        }
        writableStreamFinishInFlightWriteWithError(ws, reason);
      });
    }

    function writableStreamDefaultControllerAdvanceQueueIfNeeded(ctrl) {
      const ws = ctrl._stream;
      if (!ctrl._started) return;
      if (ws._inFlightWriteRequest !== undefined) return;
      const state = ws._state;
      if (state === 'erroring') {
        writableStreamFinishErroring(ws);
        return;
      }
      if (ctrl._queue.length === 0) return;
      const value = peekQueueValue(ctrl);
      if (value === CLOSE_SENTINEL) {
        writableStreamDefaultControllerProcessClose(ctrl);
      } else {
        writableStreamDefaultControllerProcessWrite(ctrl, value);
      }
    }

    function writableStreamDefaultControllerClose(ctrl) {
      enqueueValueWithSize(ctrl, CLOSE_SENTINEL, 0);
      writableStreamDefaultControllerAdvanceQueueIfNeeded(ctrl);
    }

    function writableStreamDefaultControllerWrite(ctrl, chunk, chunkSize) {
      try {
        enqueueValueWithSize(ctrl, chunk, chunkSize);
      } catch (e) {
        writableStreamDefaultControllerErrorIfNeeded(ctrl, e);
        return;
      }
      const ws = ctrl._stream;
      if (!writableStreamCloseQueuedOrInFlight(ws) && ws._state === 'writable') {
        const backpressure = writableStreamDefaultControllerGetBackpressure(ctrl);
        writableStreamUpdateBackpressure(ws, backpressure);
      }
      writableStreamDefaultControllerAdvanceQueueIfNeeded(ctrl);
    }

    function setUpWritableStreamDefaultController(ws, ctrlObj, startAlgorithm, writeAlgorithm, closeAlgorithm, abortAlgorithm, highWaterMark, sizeAlgorithm) {
      const AbortCtrl = getAbortController();
      const abortController = new AbortCtrl();
      const ctrl = {
        _obj: ctrlObj,
        _stream: ws,
        _abortController: abortController,
        _signal: abortController.signal,
        _queue: [],
        _queueTotalSize: 0,
        _started: false,
        _strategySizeAlgorithm: sizeAlgorithm,
        _strategyHWM: highWaterMark,
        _writeAlgorithm: writeAlgorithm,
        _closeAlgorithm: closeAlgorithm,
        _abortAlgorithm: abortAlgorithm,
        _abortSteps(reason) {
          const result = ctrl._abortAlgorithm(reason);
          writableStreamDefaultControllerClearAlgorithms(ctrl);
          return result;
        },
        _errorSteps() {
          resetQueue(ctrl);
        },
      };
      _FunctionCall.call(_WeakMapSet, wsCtrlSlot, ctrlObj, ctrl);
      ws._controller = ctrl;

      const backpressure = writableStreamDefaultControllerGetBackpressure(ctrl);
      writableStreamUpdateBackpressure(ws, backpressure);

      const startResult = startAlgorithm();
      const startPromise = promiseResolvedWith(startResult);
      uponPromise(startPromise, () => {
        ctrl._started = true;
        writableStreamDefaultControllerAdvanceQueueIfNeeded(ctrl);
      }, r => {
        ctrl._started = true;
        writableStreamDealWithRejection(ws, r);
      });
      return ctrl;
    }

    function setUpWritableStreamDefaultControllerFromUnderlyingSink(ws, underlyingSink, underlyingSinkDict, highWaterMark, sizeAlgorithm) {
      const realm = ws._realm || mainRealmCtx;
      const ctrlObj = new realm.WritableStreamDefaultController(INTERNAL);
      const startAlgorithm = underlyingSinkDict.start !== undefined
        ? () => _FunctionCall.call(underlyingSinkDict.start, underlyingSink, ctrlObj)
        : () => undefined;
      const writeAlgorithm = underlyingSinkDict.write !== undefined
        ? chunk => promiseCall(underlyingSinkDict.write, underlyingSink, [chunk, ctrlObj])
        : () => promiseResolvedWith(undefined);
      const closeAlgorithm = underlyingSinkDict.close !== undefined
        ? () => promiseCall(underlyingSinkDict.close, underlyingSink, [])
        : () => promiseResolvedWith(undefined);
      const abortAlgorithm = underlyingSinkDict.abort !== undefined
        ? reason => promiseCall(underlyingSinkDict.abort, underlyingSink, [reason])
        : () => promiseResolvedWith(undefined);
      return setUpWritableStreamDefaultController(ws, ctrlObj, startAlgorithm, writeAlgorithm, closeAlgorithm, abortAlgorithm, highWaterMark, sizeAlgorithm);
    }

    // =========================================================================
    // TransformStream Abstract Operations (§6.3)
    // =========================================================================

    function transformStreamSetBackpressure(ts, backpressure) {
      if (ts._backpressureChangePromiseCap !== undefined) {
        ts._backpressureChangePromiseCap.resolve(undefined);
      }
      ts._backpressureChangePromiseCap = newPromiseCapability();
      ts._backpressure = backpressure;
    }

    function transformStreamError(ts, e) {
      readableStreamDefaultControllerError(ts._readable._controller, e);
      transformStreamErrorWritableAndUnblockWrite(ts, e);
    }

    function transformStreamErrorWritableAndUnblockWrite(ts, e) {
      transformStreamDefaultControllerClearAlgorithms(ts._controller);
      writableStreamDefaultControllerErrorIfNeeded(ts._writable._controller, e);
      transformStreamUnblockWrite(ts);
    }

    function transformStreamUnblockWrite(ts) {
      if (ts._backpressure) {
        transformStreamSetBackpressure(ts, false);
      }
    }

    function transformStreamDefaultControllerClearAlgorithms(ctrl) {
      ctrl._transformAlgorithm = undefined;
      ctrl._flushAlgorithm = undefined;
      ctrl._cancelAlgorithm = undefined;
    }

    function transformStreamDefaultControllerEnqueue(ctrl, chunk) {
      const ts = ctrl._stream;
      const readableController = ts._readable._controller;
      if (!readableStreamDefaultControllerCanCloseOrEnqueue(readableController)) {
        throw new _TypeError('Readable side is not in a state that permits enqueue');
      }
      try {
        readableStreamDefaultControllerEnqueue(readableController, chunk);
      } catch (e) {
        transformStreamErrorWritableAndUnblockWrite(ts, e);
        throw ts._readable._storedError;
      }
      const backpressure = !readableStreamDefaultControllerShouldCallPull(readableController);
      if (backpressure !== ts._backpressure) {
        transformStreamSetBackpressure(ts, true);
      }
    }

    function transformStreamDefaultControllerError(ctrl, e) {
      transformStreamError(ctrl._stream, e);
    }

    function transformStreamDefaultControllerTerminate(ctrl) {
      const ts = ctrl._stream;
      const readableController = ts._readable._controller;
      readableStreamDefaultControllerClose(readableController);
      const error = new _TypeError('TransformStream has been terminated');
      transformStreamErrorWritableAndUnblockWrite(ts, error);
    }

    function transformStreamDefaultControllerPerformTransform(ctrl, chunk) {
      const transformPromise = ctrl._transformAlgorithm(chunk);
      return transformPromiseWith(transformPromise, undefined, r => {
        transformStreamError(ctrl._stream, r);
        throw r;
      });
    }

    function transformStreamDefaultSinkWriteAlgorithm(ts, chunk) {
      const ctrl = ts._controller;
      if (ts._backpressure) {
        const backpressureChangePromise = ts._backpressureChangePromiseCap.promise;
        return transformPromiseWith(backpressureChangePromise, () => {
          const writable = ts._writable;
          if (writable._state === 'erroring') throw writable._storedError;
          return transformStreamDefaultControllerPerformTransform(ctrl, chunk);
        });
      }
      return transformStreamDefaultControllerPerformTransform(ctrl, chunk);
    }

    function transformStreamDefaultSinkAbortAlgorithm(ts, reason) {
      const ctrl = ts._controller;
      if (ctrl._finishPromiseCap !== undefined) return ctrl._finishPromiseCap.promise;
      ctrl._finishPromiseCap = newPromiseCapability();
      const cancelPromise = ctrl._cancelAlgorithm(reason);
      transformStreamDefaultControllerClearAlgorithms(ctrl);
      uponPromise(cancelPromise, () => {
        if (ts._readable._state === 'errored') {
          ctrl._finishPromiseCap.reject(ts._readable._storedError);
        } else {
          readableStreamDefaultControllerError(ts._readable._controller, reason);
          ctrl._finishPromiseCap.resolve(undefined);
        }
      }, r => {
        readableStreamDefaultControllerError(ts._readable._controller, r);
        ctrl._finishPromiseCap.reject(r);
      });
      return ctrl._finishPromiseCap.promise;
    }

    function transformStreamDefaultSinkCloseAlgorithm(ts) {
      const ctrl = ts._controller;
      if (ctrl._finishPromiseCap !== undefined) return ctrl._finishPromiseCap.promise;
      ctrl._finishPromiseCap = newPromiseCapability();
      const flushPromise = ctrl._flushAlgorithm();
      transformStreamDefaultControllerClearAlgorithms(ctrl);
      uponPromise(flushPromise, () => {
        if (ts._readable._state === 'errored') {
          ctrl._finishPromiseCap.reject(ts._readable._storedError);
        } else {
          readableStreamDefaultControllerClose(ts._readable._controller);
          ctrl._finishPromiseCap.resolve(undefined);
        }
      }, r => {
        readableStreamDefaultControllerError(ts._readable._controller, r);
        ctrl._finishPromiseCap.reject(r);
      });
      return ctrl._finishPromiseCap.promise;
    }

    function transformStreamDefaultSourcePullAlgorithm(ts) {
      transformStreamSetBackpressure(ts, false);
      return ts._backpressureChangePromiseCap.promise;
    }

    function transformStreamDefaultSourceCancelAlgorithm(ts, reason) {
      const ctrl = ts._controller;
      if (ctrl._finishPromiseCap !== undefined) return ctrl._finishPromiseCap.promise;
      ctrl._finishPromiseCap = newPromiseCapability();
      const cancelPromise = ctrl._cancelAlgorithm(reason);
      transformStreamDefaultControllerClearAlgorithms(ctrl);
      uponPromise(cancelPromise, () => {
        if (ts._writable._state === 'errored') {
          ctrl._finishPromiseCap.reject(ts._writable._storedError);
        } else {
          writableStreamDefaultControllerErrorIfNeeded(ts._writable._controller, reason);
          transformStreamUnblockWrite(ts);
          ctrl._finishPromiseCap.resolve(undefined);
        }
      }, r => {
        writableStreamDefaultControllerErrorIfNeeded(ts._writable._controller, r);
        transformStreamUnblockWrite(ts);
        ctrl._finishPromiseCap.reject(r);
      });
      return ctrl._finishPromiseCap.promise;
    }

    function initializeTransformStream(streamObj, startPromise, writableHWM, writableSizeAlg, readableHWM, readableSizeAlg, realm) {
      const r = realm || mainRealmCtx;
      const ts = {
        _obj: streamObj,
        _writable: undefined,
        _readable: undefined,
        _writableObj: undefined,
        _readableObj: undefined,
        _backpressure: undefined,
        _backpressureChangePromiseCap: undefined,
        _controller: undefined,
        _realm: r,
      };
      const writableObj = new r.WritableStream(INTERNAL);
      const ws = getWS(writableObj);
      setUpWritableStreamDefaultController(
        ws, new r.WritableStreamDefaultController(INTERNAL),
        () => startPromise,
        chunk => transformStreamDefaultSinkWriteAlgorithm(ts, chunk),
        () => transformStreamDefaultSinkCloseAlgorithm(ts),
        reason => transformStreamDefaultSinkAbortAlgorithm(ts, reason),
        writableHWM, writableSizeAlg
      );
      const readableObj = new r.ReadableStream(INTERNAL);
      const rs = getRS(readableObj);
      setUpReadableStreamDefaultController(
        rs, new r.ReadableStreamDefaultController(INTERNAL),
        () => startPromise,
        () => transformStreamDefaultSourcePullAlgorithm(ts),
        reason => transformStreamDefaultSourceCancelAlgorithm(ts, reason),
        readableHWM, readableSizeAlg
      );
      ts._writable = ws;
      ts._readable = rs;
      ts._writableObj = writableObj;
      ts._readableObj = readableObj;
      transformStreamSetBackpressure(ts, true);
      _FunctionCall.call(_WeakMapSet, tsSlot, streamObj, ts);
      return ts;
    }

    function setUpTransformStreamDefaultController(ts, ctrlObj, transformAlgorithm, flushAlgorithm, cancelAlgorithm) {
      const ctrl = {
        _obj: ctrlObj,
        _stream: ts,
        _transformAlgorithm: transformAlgorithm,
        _flushAlgorithm: flushAlgorithm,
        _cancelAlgorithm: cancelAlgorithm,
        _finishPromiseCap: undefined,
      };
      _FunctionCall.call(_WeakMapSet, tsCtrlSlot, ctrlObj, ctrl);
      ts._controller = ctrl;
      return ctrl;
    }

    // =========================================================================
    // Public WebIDL Classes (parameterized by realm context for cross-realm)
    // =========================================================================

    function createStreamClasses(rCtx) {
      const RTypeError = rCtx.TypeError;
      const RRangeError = rCtx.RangeError;

    class ReadableStreamDefaultController {
      constructor() {
        if (arguments[0] !== INTERNAL) throw new RTypeError('Illegal constructor');
      }
      get desiredSize() {
        return readableStreamDefaultControllerGetDesiredSize(getRSDefCtrl(this, RTypeError));
      }
      close() {
        const ctrl = getRSDefCtrl(this, RTypeError);
        if (!readableStreamDefaultControllerCanCloseOrEnqueue(ctrl)) {
          throw new RTypeError('Cannot close a stream that is not readable or already closing');
        }
        readableStreamDefaultControllerClose(ctrl, rCtx);
      }
      enqueue(chunk = undefined, options = undefined) {
        const ctrl = getRSDefCtrl(this, RTypeError);
        let transfer;
        if (options !== undefined && options !== null) {
          if (!typeIsObject(options)) {
            throw new RTypeError('options must be an object');
          }
          const rawTransfer = options.transfer;
          if (rawTransfer !== undefined) {
            transfer = _ArrayFrom(rawTransfer);
          }
        }
        if (transfer && transfer.length > 0 && !ctrl._stream._isOwning) {
          throw new RTypeError('Cannot transfer chunks in a non-owning ReadableStream');
        }
        if (!readableStreamDefaultControllerCanCloseOrEnqueue(ctrl)) {
          throw new RTypeError('Cannot enqueue into a stream that is not readable or already closing');
        }
        if (ctrl._stream._isOwning && transfer && transfer.length > 0) {
          const sc = targetGlobal.structuredClone;
          if (typeof sc === 'function') {
            chunk = sc(chunk, { transfer });
          }
        }
        readableStreamDefaultControllerEnqueue(ctrl, chunk);
      }
      error(e = undefined) {
        readableStreamDefaultControllerError(getRSDefCtrl(this, RTypeError), e);
      }
    }
    defineToStringTag(ReadableStreamDefaultController, 'ReadableStreamDefaultController');

    class ReadableStreamBYOBRequest {
      constructor() {
        if (arguments[0] !== INTERNAL) throw new _TypeError('Illegal constructor');
        _FunctionCall.call(_WeakMapSet, rsByobReqSlot, this, { _controller: arguments[1], _view: arguments[2] });
      }
      get view() {
        return getRSByobReq(this)._view;
      }
      respond(bytesWritten) {
        const req = getRSByobReq(this);
        if (req._controller === undefined) {
          throw new _TypeError('This BYOB request has been invalidated');
        }
        if (isDetachedBuffer(req._view.buffer)) {
          throw new _TypeError("The BYOB request's buffer has been detached");
        }
        const n = enforceRangeUnsignedLongLong(bytesWritten);
        byobRespond(req._controller, n);
      }
      respondWithNewView(view) {
        const req = getRSByobReq(this);
        if (req._controller === undefined) {
          throw new _TypeError('This BYOB request has been invalidated');
        }
        if (!_ArrayBufferIsView(view)) {
          throw new _TypeError('view must be an ArrayBufferView');
        }
        if (isSharedArrayBuffer(view.buffer)) {
          throw new _TypeError('view cannot be backed by a SharedArrayBuffer');
        }
        if (isDetachedBuffer(view.buffer)) {
          throw new _TypeError("The given view's buffer has been detached");
        }
        byobRespondWithNewView(req._controller, view);
      }
    }
    defineToStringTag(ReadableStreamBYOBRequest, 'ReadableStreamBYOBRequest');

    class ReadableByteStreamController {
      constructor() {
        if (arguments[0] !== INTERNAL) throw new _TypeError('Illegal constructor');
      }
      get byobRequest() {
        return readableByteStreamControllerGetBYOBRequest(getRSByteCtrl(this));
      }
      get desiredSize() {
        return readableByteStreamControllerGetDesiredSize(getRSByteCtrl(this));
      }
      close() {
        const ctrl = getRSByteCtrl(this);
        if (ctrl._closeRequested) throw new _TypeError('Stream is already closing');
        if (ctrl._stream._state !== 'readable') throw new _TypeError('Stream is not readable');
        readableByteStreamControllerClose(ctrl);
      }
      enqueue(chunk) {
        const ctrl = getRSByteCtrl(this);
        if (!_ArrayBufferIsView(chunk)) {
          throw new _TypeError('chunk must be an ArrayBufferView');
        }
        if (isSharedArrayBuffer(chunk.buffer)) {
          throw new _TypeError('chunk cannot be backed by a SharedArrayBuffer');
        }
        if (chunk.byteLength === 0) {
          throw new _TypeError('chunk must have non-zero byteLength');
        }
        if (arrayBufferByteLength(chunk.buffer) === 0) {
          throw new _TypeError("chunk's buffer must have non-zero byteLength");
        }
        if (ctrl._closeRequested) throw new _TypeError('Stream is already closing');
        if (ctrl._stream._state !== 'readable') throw new _TypeError('Stream is not readable');
        readableByteStreamControllerEnqueue(ctrl, chunk);
      }
      error(e = undefined) {
        readableByteStreamControllerError(getRSByteCtrl(this), e);
      }
    }
    defineToStringTag(ReadableByteStreamController, 'ReadableByteStreamController');

    class ReadableStreamDefaultReader {
      constructor(stream) {
        let rs;
        if (stream === INTERNAL) {
          rs = arguments[1];
        } else {
          rs = getRS(stream, RTypeError);
        }
        if (isReadableStreamLocked(rs)) {
          throw new RTypeError('ReadableStream is already locked to a reader');
        }
        const readerState = {
          _obj: this,
          _kind: 'default',
          _stream: undefined,
          _closedPromiseCap: undefined,
          _readRequests: [],
        };
        readableStreamReaderGenericInitialize(readerState, rs, rCtx);
        _FunctionCall.call(_WeakMapSet, rsDefReaderSlot, this, readerState);
      }
      get closed() {
        try {
          return getRSDefReader(this, RTypeError)._closedPromiseCap.promise;
        } catch (e) {
          return promiseRejectedWithInRealm(rCtx, e);
        }
      }
      cancel(reason = undefined) {
        let readerState;
        try { readerState = getRSDefReader(this, RTypeError); } catch (e) { return promiseRejectedWithInRealm(rCtx, e); }
        if (readerState._stream === undefined) {
          return promiseRejectedWithInRealm(rCtx, new RTypeError('Reader is not associated with a stream'));
        }
        return readableStreamReaderGenericCancel(readerState, reason, rCtx);
      }
      read() {
        let readerState;
        try { readerState = getRSDefReader(this, RTypeError); } catch (e) { return promiseRejectedWithInRealm(rCtx, e); }
        if (readerState._stream === undefined) {
          return promiseRejectedWithInRealm(rCtx, new RTypeError('Reader is not associated with a stream'));
        }
        const cap = newPromiseCapabilityInRealm(readerState._realm);
        readableStreamDefaultReaderRead(readerState, {
          chunkSteps(chunk, callRealm) { cap.resolve(createIterResult(chunk, false, callRealm || readerState._realm)); },
          closeSteps(callRealm) { cap.resolve(createIterResult(undefined, true, callRealm || readerState._realm)); },
          errorSteps(e) { cap.reject(e); },
        });
        return cap.promise;
      }
      releaseLock() {
        const readerState = getRSDefReader(this, RTypeError);
        if (readerState._stream === undefined) return;
        readableStreamDefaultReaderRelease(readerState);
      }
    }
    defineToStringTag(ReadableStreamDefaultReader, 'ReadableStreamDefaultReader');

    class ReadableStreamBYOBReader {
      constructor(stream) {
        let rs;
        if (stream === INTERNAL) {
          rs = arguments[1];
        } else {
          rs = getRS(stream, RTypeError);
        }
        if (rs._controller._kind !== 'byte') {
          throw new RTypeError('Cannot create a BYOB reader for a non-byte ReadableStream');
        }
        if (isReadableStreamLocked(rs)) {
          throw new RTypeError('ReadableStream is already locked to a reader');
        }
        const readerState = {
          _obj: this,
          _kind: 'byob',
          _stream: undefined,
          _closedPromiseCap: undefined,
          _readIntoRequests: [],
        };
        readableStreamReaderGenericInitialize(readerState, rs, rCtx);
        _FunctionCall.call(_WeakMapSet, rsByobReaderSlot, this, readerState);
      }
      get closed() {
        try {
          return getRSByobReader(this)._closedPromiseCap.promise;
        } catch (e) {
          return promiseRejectedWith(e);
        }
      }
      cancel(reason = undefined) {
        let readerState;
        try { readerState = getRSByobReader(this); } catch (e) { return promiseRejectedWith(e); }
        if (readerState._stream === undefined) {
          return promiseRejectedWith(new _TypeError('Reader is not associated with a stream'));
        }
        return readableStreamReaderGenericCancel(readerState, reason);
      }
      read(view, options = undefined) {
        let readerState;
        try { readerState = getRSByobReader(this); } catch (e) { return promiseRejectedWith(e); }
        if (!_ArrayBufferIsView(view)) {
          return promiseRejectedWith(new _TypeError('view must be an ArrayBufferView'));
        }
        if (isSharedArrayBuffer(view.buffer)) {
          return promiseRejectedWith(new _TypeError('view cannot be backed by a SharedArrayBuffer'));
        }
        let min = 1;
        if (options !== undefined && options !== null) {
          if (!typeIsObject(options)) {
            return promiseRejectedWith(new _TypeError('options must be an object'));
          }
          if (options.min !== undefined) {
            try { min = enforceRangeUnsignedLongLong(options.min); } catch (e) { return promiseRejectedWith(e); }
            if (min === 0) return promiseRejectedWith(new _TypeError('min must be greater than 0'));
          }
        }
        if (isDetachedBuffer(view.buffer)) {
          return promiseRejectedWith(new _TypeError("view's buffer is detached"));
        }
        if (view.byteLength === 0) {
          return promiseRejectedWith(new _TypeError('view must have non-zero byteLength'));
        }
        if (arrayBufferByteLength(view.buffer) === 0) {
          return promiseRejectedWith(new _TypeError("view's buffer must have non-zero byteLength"));
        }
        const elementSize = getViewElementSize(view);
        if (min > view.byteLength / elementSize) {
          return promiseRejectedWith(new _RangeError('min is greater than the number of elements in view'));
        }
        if (readerState._stream === undefined) {
          return promiseRejectedWith(new _TypeError('Reader is not associated with a stream'));
        }
        const rs = readerState._stream;
        rs._disturbed = true;
        if (rs._state === 'errored') {
          return promiseRejectedWith(rs._storedError);
        }
        const cap = newPromiseCapability();
        readableByteStreamControllerPullInto(rs._controller, view, min, {
          chunkSteps(chunk) { cap.resolve({ value: chunk, done: false }); },
          closeSteps(chunk) { cap.resolve({ value: chunk, done: true }); },
          errorSteps(e) { cap.reject(e); },
        });
        return cap.promise;
      }
      releaseLock() {
        const readerState = getRSByobReader(this);
        if (readerState._stream === undefined) return;
        readableStreamBYOBReaderRelease(readerState);
      }
    }
    defineToStringTag(ReadableStreamBYOBReader, 'ReadableStreamBYOBReader');

    // ReadableStream Async Iterator Prototype (§4.2.5 + WebIDL §3.7.10 ongoingPromise)
    const rsAsyncIterSlot = new _WeakMap();
    const END_OF_ITER = Symbol('end-of-iter');
    const ReadableStreamAsyncIteratorPrototype = _create(AsyncIteratorPrototype);
    _defineProperties(ReadableStreamAsyncIteratorPrototype, {
      next: {
        value: function next() {
          const iter = _FunctionCall.call(_WeakMapGet, rsAsyncIterSlot, this);
          if (!iter) return promiseRejectedWith(new _TypeError('Illegal invocation'));
          let p;
          const clearOngoing = () => {
            if (iter._ongoingPromise === p) iter._ongoingPromise = null;
          };
          const nextSteps = () => {
            if (iter._isFinished) {
              clearOngoing();
              return promiseResolvedWith({ value: undefined, done: true });
            }
            const reader = iter._reader;
            if (reader._stream === undefined) {
              iter._isFinished = true;
              clearOngoing();
              return promiseResolvedWith({ value: undefined, done: true });
            }
            const innerCap = newPromiseCapability();
            readableStreamDefaultReaderRead(reader, {
              chunkSteps(chunk) {
                innerCap.resolve({ tag: 0, value: chunk });
              },
              closeSteps() {
                readableStreamDefaultReaderRelease(reader);
                innerCap.resolve({ tag: 1, value: undefined });
              },
              errorSteps(e) {
                readableStreamDefaultReaderRelease(reader);
                innerCap.reject(e);
              },
            });
            return transformPromiseWith(innerCap.promise, res => {
              clearOngoing();
              if (res.tag === 1) {
                iter._isFinished = true;
                return { value: undefined, done: true };
              }
              return { value: res.value, done: false };
            }, e => {
              clearOngoing();
              iter._isFinished = true;
              throw e;
            });
          };
          p = iter._ongoingPromise
            ? transformPromiseWith(iter._ongoingPromise, nextSteps, nextSteps)
            : nextSteps();
          iter._ongoingPromise = p;
          return p;
        },
        writable: true, enumerable: true, configurable: true,
      },
      return: {
        value: function return_(value) {
          const iter = _FunctionCall.call(_WeakMapGet, rsAsyncIterSlot, this);
          if (!iter) return promiseRejectedWith(new _TypeError('Illegal invocation'));
          let p;
          const clearOngoing = () => {
            if (iter._ongoingPromise === p) iter._ongoingPromise = null;
          };
          const returnSteps = () => {
            if (iter._isFinished) {
              clearOngoing();
              return promiseResolvedWith({ value, done: true });
            }
            iter._isFinished = true;
            const reader = iter._reader;
            if (reader._stream === undefined) {
              clearOngoing();
              return promiseResolvedWith({ value, done: true });
            }
            if (!iter._preventCancel) {
              const result = readableStreamReaderGenericCancel(reader, value);
              readableStreamDefaultReaderRelease(reader);
              return transformPromiseWith(result, () => {
                clearOngoing();
                return { value, done: true };
              }, e => {
                clearOngoing();
                throw e;
              });
            }
            readableStreamDefaultReaderRelease(reader);
            clearOngoing();
            return promiseResolvedWith({ value, done: true });
          };
          p = iter._ongoingPromise
            ? transformPromiseWith(iter._ongoingPromise, returnSteps, returnSteps)
            : returnSteps();
          iter._ongoingPromise = p;
          return p;
        },
        writable: true, enumerable: true, configurable: true,
      },
    });
    _defineProperty(ReadableStreamAsyncIteratorPrototype.return, 'name', { value: 'return', configurable: true });

    class ReadableStream {
      constructor(underlyingSource = {}, strategy = {}) {
        const rs = initializeReadableStream(this, rCtx);
        if (underlyingSource === INTERNAL) return;
        if (underlyingSource === null) {
          throw new RTypeError('underlyingSource cannot be null');
        }
        if (!typeIsObject(underlyingSource)) {
          throw new RTypeError('underlyingSource must be an object');
        }
        const strategyDict = convertQueuingStrategy(strategy);
        // Convert UnderlyingSource dictionary in WebIDL lexicographical order:
        // autoAllocateChunkSize, cancel, pull, start, type.
        const rawAutoAlloc = underlyingSource.autoAllocateChunkSize;
        const autoAllocateChunkSize = rawAutoAlloc !== undefined ? enforceRangeUnsignedLongLong(rawAutoAlloc) : undefined;
        const cancel = underlyingSource.cancel;
        if (cancel !== undefined && typeof cancel !== 'function') {
          throw new RTypeError('underlyingSource.cancel must be a function');
        }
        const pull = underlyingSource.pull;
        if (pull !== undefined && typeof pull !== 'function') {
          throw new RTypeError('underlyingSource.pull must be a function');
        }
        const start = underlyingSource.start;
        if (start !== undefined && typeof start !== 'function') {
          throw new RTypeError('underlyingSource.start must be a function');
        }
        const type = underlyingSource.type;
        const typeStr = type === undefined ? undefined : String(type);
        const underlyingSourceDict = { autoAllocateChunkSize, cancel, pull, start, type: typeStr };

        if (typeStr === 'bytes') {
          if (strategyDict.size !== undefined) {
            throw new RRangeError('The strategy for a byte stream cannot have a size function');
          }
          const highWaterMark = extractHighWaterMark(strategyDict, 0);
          setUpReadableByteStreamControllerFromUnderlyingSource(rs, underlyingSource, underlyingSourceDict, highWaterMark);
        } else if (typeStr === 'owning') {
          rs._isOwning = true;
          const sizeAlgorithm = extractSizeAlgorithm(strategyDict);
          const highWaterMark = extractHighWaterMark(strategyDict, 1);
          setUpReadableStreamDefaultControllerFromUnderlyingSource(rs, underlyingSource, underlyingSourceDict, highWaterMark, sizeAlgorithm);
        } else if (typeStr === undefined) {
          const sizeAlgorithm = extractSizeAlgorithm(strategyDict);
          const highWaterMark = extractHighWaterMark(strategyDict, 1);
          setUpReadableStreamDefaultControllerFromUnderlyingSource(rs, underlyingSource, underlyingSourceDict, highWaterMark, sizeAlgorithm);
        } else {
          throw new RTypeError(`Invalid ReadableStream type: '${typeStr}'`);
        }
      }

      static from(asyncIterable) {
        if (!typeIsObject(asyncIterable)) {
          throw new _TypeError('ReadableStream.from requires an object');
        }
        let iteratorMethod = asyncIterable[_SymbolAsyncIterator];
        let iterator;
        if (iteratorMethod !== undefined && iteratorMethod !== null) {
          if (typeof iteratorMethod !== 'function') throw new _TypeError('Symbol.asyncIterator is not callable');
          iterator = _FunctionCall.call(iteratorMethod, asyncIterable);
          if (!typeIsObject(iterator)) throw new _TypeError('Async iterator must be an object');
        } else {
          iteratorMethod = asyncIterable[_SymbolIterator];
          if (iteratorMethod === undefined || iteratorMethod === null) {
            throw new _TypeError('Value is not iterable');
          }
          if (typeof iteratorMethod !== 'function') throw new _TypeError('Symbol.iterator is not callable');
          const syncIter = _FunctionCall.call(iteratorMethod, asyncIterable);
          if (!typeIsObject(syncIter)) throw new _TypeError('Iterator must be an object');
          const syncNext = syncIter.next;
          iterator = {
            next() {
              try {
                const r = _FunctionCall.call(syncNext, syncIter);
                if (!typeIsObject(r)) return promiseRejectedWith(new _TypeError('Iterator result is not an object'));
                const done = Boolean(r.done);
                const val = r.value;
                return transformPromiseWith(promiseResolvedWith(val), v => ({ value: v, done }));
              } catch (e) {
                return promiseRejectedWith(e);
              }
            },
            return(reason) {
              try {
                const ret = syncIter.return;
                if (ret === undefined || ret === null) return promiseResolvedWith({ value: undefined, done: true });
                if (typeof ret !== 'function') return promiseRejectedWith(new _TypeError('return is not callable'));
                const r = _FunctionCall.call(ret, syncIter, reason);
                if (!typeIsObject(r)) return promiseRejectedWith(new _TypeError('Iterator result is not an object'));
                const done = Boolean(r.done);
                return transformPromiseWith(promiseResolvedWith(r.value), v => ({ value: v, done }));
              } catch (e) {
                return promiseRejectedWith(e);
              }
            },
          };
        }
        const nextMethod = iterator.next;
        if (typeof nextMethod !== 'function') throw new _TypeError('Iterator next is not callable');

        const rsObj = new ReadableStream(INTERNAL);
        const rs = getRS(rsObj);
        const ctrlObj = new ReadableStreamDefaultController(INTERNAL);
        let ctrl;
        ctrl = setUpReadableStreamDefaultController(
          rs, ctrlObj,
          () => undefined,
          () => {
            let nextPromise;
            try {
              const nextResult = _FunctionCall.call(nextMethod, iterator);
              nextPromise = promiseResolvedWith(nextResult);
            } catch (e) {
              return promiseRejectedWith(e);
            }
            return transformPromiseWith(nextPromise, iterResult => {
              if (!typeIsObject(iterResult)) throw new _TypeError('Iterator result must be an object');
              if (Boolean(iterResult.done)) {
                readableStreamDefaultControllerClose(ctrl);
              } else {
                readableStreamDefaultControllerEnqueue(ctrl, iterResult.value);
              }
            });
          },
          reason => {
            let returnMethod;
            try {
              returnMethod = iterator.return;
            } catch (e) {
              return promiseRejectedWith(e);
            }
            if (returnMethod === undefined || returnMethod === null) return promiseResolvedWith(undefined);
            if (typeof returnMethod !== 'function') return promiseRejectedWith(new _TypeError('Iterator return is not callable'));
            let returnPromise;
            try {
              returnPromise = promiseResolvedWith(_FunctionCall.call(returnMethod, iterator, reason));
            } catch (e) {
              return promiseRejectedWith(e);
            }
            return transformPromiseWith(returnPromise, iterResult => {
              if (!typeIsObject(iterResult)) throw new _TypeError('Iterator return result must be an object');
              return undefined;
            });
          },
          0, () => 1
        );
        return rsObj;
      }

      get locked() {
        return isReadableStreamLocked(getRS(this));
      }

      cancel(reason = undefined) {
        let rs;
        try { rs = getRS(this, RTypeError); } catch (e) { return promiseRejectedWithInRealm(rCtx, e); }
        if (isReadableStreamLocked(rs)) {
          return promiseRejectedWithInRealm(rCtx, new RTypeError('Cannot cancel a locked ReadableStream'));
        }
        return readableStreamCancel(rs, reason, rCtx);
      }

      getReader(options = undefined) {
        const rs = getRS(this, RTypeError);
        if (options !== undefined && options !== null && !typeIsObject(options)) {
          throw new RTypeError('options must be an object');
        }
        const mode = options != null ? options.mode : undefined;
        const realm = rs._realm || rCtx;
        if (mode === undefined) {
          return new realm.ReadableStreamDefaultReader(INTERNAL, rs);
        }
        if (String(mode) === 'byob') {
          return new realm.ReadableStreamBYOBReader(INTERNAL, rs);
        }
        throw new RTypeError(`Invalid reader mode: '${String(mode)}'`);
      }

      pipeThrough(transform, options = undefined) {
        const rs = getRS(this);
        if (!typeIsObject(transform)) {
          throw new _TypeError('transform must be an object');
        }
        // WebIDL ReadableWritablePair dictionary order: readable, writable
        // Validate readable BEFORE accessing writable.
        const readable = transform.readable;
        if (!isRS(readable)) throw new _TypeError('transform.readable must be a ReadableStream');
        const writable = transform.writable;
        if (!isWS(writable)) throw new _TypeError('transform.writable must be a WritableStream');
        const ws = getWS(writable);
        // Convert StreamPipeOptions: preventAbort, preventCancel, preventClose, signal
        if (options !== undefined && options !== null && !typeIsObject(options)) {
          throw new _TypeError('options must be an object');
        }
        const preventAbort = Boolean(options && options.preventAbort);
        const preventCancel = Boolean(options && options.preventCancel);
        const preventClose = Boolean(options && options.preventClose);
        const signal = options ? options.signal : undefined;
        if (signal !== undefined && !isAbortSignal(signal)) {
          throw new _TypeError('options.signal must be an AbortSignal');
        }
        if (isReadableStreamLocked(rs)) throw new _TypeError('ReadableStream is locked');
        if (isWritableStreamLocked(ws)) throw new _TypeError('WritableStream is locked');
        const promise = readableStreamPipeTo(rs, ws, preventClose, preventAbort, preventCancel, signal);
        setPromiseIsHandledToTrue(promise);
        return readable;
      }

      pipeTo(destination, options = undefined) {
        let rs, ws;
        try {
          rs = getRS(this);
          ws = getWS(destination);
          if (options !== undefined && options !== null && !typeIsObject(options)) {
            throw new _TypeError('options must be an object');
          }
          const preventAbort = Boolean(options && options.preventAbort);
          const preventCancel = Boolean(options && options.preventCancel);
          const preventClose = Boolean(options && options.preventClose);
          const signal = options ? options.signal : undefined;
          if (signal !== undefined && !isAbortSignal(signal)) {
            throw new _TypeError('options.signal must be an AbortSignal');
          }
          if (isReadableStreamLocked(rs)) throw new _TypeError('ReadableStream is locked');
          if (isWritableStreamLocked(ws)) throw new _TypeError('WritableStream is locked');
          return readableStreamPipeTo(rs, ws, preventClose, preventAbort, preventCancel, signal);
        } catch (e) {
          return promiseRejectedWith(e);
        }
      }

      tee() {
        const rs = getRS(this, RTypeError);
        if (isReadableStreamLocked(rs)) {
          throw new RTypeError('Cannot tee a locked ReadableStream');
        }
        if (rs._controller._kind === 'byte') {
          return readableByteStreamTee(rs);
        }
        return readableStreamDefaultTee(rs, !!rs._isOwning);
      }

      values(options = undefined) {
        const rs = getRS(this);
        if (options !== undefined && options !== null && !typeIsObject(options)) {
          throw new _TypeError('options must be an object');
        }
        const preventCancel = Boolean(options && options.preventCancel);
        const reader = acquireReadableStreamDefaultReader(rs);
        const iter = _create(ReadableStreamAsyncIteratorPrototype);
        _FunctionCall.call(_WeakMapSet, rsAsyncIterSlot, iter, { _reader: reader, _preventCancel: preventCancel, _ongoingPromise: null, _isFinished: false });
        return iter;
      }
    }
    _defineProperty(ReadableStream.prototype, _SymbolAsyncIterator, {
      value: ReadableStream.prototype.values, writable: true, enumerable: false, configurable: true,
    });
    defineToStringTag(ReadableStream, 'ReadableStream');

    class WritableStreamDefaultController {
      constructor() {
        if (arguments[0] !== INTERNAL) throw new _TypeError('Illegal constructor');
      }
      get signal() {
        return getWSCtrl(this)._signal;
      }
      error(e = undefined) {
        const ctrl = getWSCtrl(this);
        if (ctrl._stream._state !== 'writable') return;
        writableStreamDefaultControllerError(ctrl, e);
      }
    }
    defineToStringTag(WritableStreamDefaultController, 'WritableStreamDefaultController');

    class WritableStreamDefaultWriter {
      constructor(stream) {
        let ws;
        if (stream === INTERNAL) {
          ws = arguments[1];
        } else {
          ws = getWS(stream);
        }
        initializeWritableStreamDefaultWriter(this, ws);
      }
      get closed() {
        try { return getWSWriter(this)._closedPromiseCap.promise; } catch (e) { return promiseRejectedWith(e); }
      }
      get desiredSize() {
        const writer = getWSWriter(this);
        if (writer._stream === undefined) {
          throw new _TypeError('Writer is not associated with a stream');
        }
        return writableStreamDefaultWriterGetDesiredSize(writer);
      }
      get ready() {
        try { return getWSWriter(this)._readyPromiseCap.promise; } catch (e) { return promiseRejectedWith(e); }
      }
      abort(reason = undefined) {
        let writer;
        try { writer = getWSWriter(this); } catch (e) { return promiseRejectedWith(e); }
        if (writer._stream === undefined) {
          return promiseRejectedWith(new _TypeError('Writer is not associated with a stream'));
        }
        return writableStreamDefaultWriterAbort(writer, reason);
      }
      close() {
        let writer;
        try { writer = getWSWriter(this); } catch (e) { return promiseRejectedWith(e); }
        const ws = writer._stream;
        if (ws === undefined) {
          return promiseRejectedWith(new _TypeError('Writer is not associated with a stream'));
        }
        if (writableStreamCloseQueuedOrInFlight(ws)) {
          return promiseRejectedWith(new _TypeError('WritableStream is already closing'));
        }
        return writableStreamDefaultWriterClose(writer);
      }
      releaseLock() {
        const writer = getWSWriter(this);
        if (writer._stream === undefined) return;
        writableStreamDefaultWriterRelease(writer);
      }
      write(chunk = undefined) {
        let writer;
        try { writer = getWSWriter(this); } catch (e) { return promiseRejectedWith(e); }
        if (writer._stream === undefined) {
          return promiseRejectedWith(new _TypeError('Writer is not associated with a stream'));
        }
        return writableStreamDefaultWriterWrite(writer, chunk);
      }
    }
    defineToStringTag(WritableStreamDefaultWriter, 'WritableStreamDefaultWriter');

    class WritableStream {
      constructor(underlyingSink = {}, strategy = {}) {
        const ws = initializeWritableStream(this, rCtx);
        if (underlyingSink === INTERNAL) return;
        if (underlyingSink === null) {
          throw new _TypeError('underlyingSink cannot be null');
        }
        if (!typeIsObject(underlyingSink)) {
          throw new _TypeError('underlyingSink must be an object');
        }
        const strategyDict = convertQueuingStrategy(strategy);
        // WebIDL UnderlyingSink dictionary order: abort, close, start, type, write.
        const abort = underlyingSink.abort;
        if (abort !== undefined && typeof abort !== 'function') throw new _TypeError('underlyingSink.abort must be a function');
        const close = underlyingSink.close;
        if (close !== undefined && typeof close !== 'function') throw new _TypeError('underlyingSink.close must be a function');
        const start = underlyingSink.start;
        if (start !== undefined && typeof start !== 'function') throw new _TypeError('underlyingSink.start must be a function');
        const type = underlyingSink.type;
        if (type !== undefined) throw new _RangeError('Invalid WritableStream type');
        const write = underlyingSink.write;
        if (write !== undefined && typeof write !== 'function') throw new _TypeError('underlyingSink.write must be a function');
        const underlyingSinkDict = { abort, close, start, type, write };

        const sizeAlgorithm = extractSizeAlgorithm(strategyDict);
        const highWaterMark = extractHighWaterMark(strategyDict, 1);
        setUpWritableStreamDefaultControllerFromUnderlyingSink(ws, underlyingSink, underlyingSinkDict, highWaterMark, sizeAlgorithm);
      }
      get locked() {
        return isWritableStreamLocked(getWS(this));
      }
      abort(reason = undefined) {
        let ws;
        try { ws = getWS(this); } catch (e) { return promiseRejectedWith(e); }
        if (isWritableStreamLocked(ws)) {
          return promiseRejectedWith(new _TypeError('Cannot abort a locked WritableStream'));
        }
        return writableStreamAbort(ws, reason);
      }
      close() {
        let ws;
        try { ws = getWS(this); } catch (e) { return promiseRejectedWith(e); }
        if (isWritableStreamLocked(ws)) {
          return promiseRejectedWith(new _TypeError('Cannot close a locked WritableStream'));
        }
        if (writableStreamCloseQueuedOrInFlight(ws)) {
          return promiseRejectedWith(new _TypeError('WritableStream is already closing'));
        }
        return writableStreamClose(ws);
      }
      getWriter() {
        const ws = getWS(this, RTypeError);
        const realm = ws._realm || rCtx;
        return new realm.WritableStreamDefaultWriter(INTERNAL, ws);
      }
    }
    defineToStringTag(WritableStream, 'WritableStream');

    class TransformStreamDefaultController {
      constructor() {
        if (arguments[0] !== INTERNAL) throw new _TypeError('Illegal constructor');
      }
      get desiredSize() {
        const ctrl = getTSCtrl(this);
        return readableStreamDefaultControllerGetDesiredSize(ctrl._stream._readable._controller);
      }
      enqueue(chunk = undefined) {
        transformStreamDefaultControllerEnqueue(getTSCtrl(this), chunk);
      }
      error(reason = undefined) {
        transformStreamDefaultControllerError(getTSCtrl(this), reason);
      }
      terminate() {
        transformStreamDefaultControllerTerminate(getTSCtrl(this));
      }
    }
    defineToStringTag(TransformStreamDefaultController, 'TransformStreamDefaultController');

    class TransformStream {
      constructor(transformer = {}, writableStrategy = {}, readableStrategy = {}) {
        if (transformer === null) {
          throw new _TypeError('transformer cannot be null');
        }
        if (!typeIsObject(transformer)) {
          throw new _TypeError('transformer must be an object');
        }
        const writableStrategyDict = convertQueuingStrategy(writableStrategy);
        const readableStrategyDict = convertQueuingStrategy(readableStrategy);
        // WebIDL Transformer dictionary order: cancel, flush, readableType, start, transform, writableType.
        const cancel = transformer.cancel;
        if (cancel !== undefined && typeof cancel !== 'function') throw new _TypeError('transformer.cancel must be a function');
        const flush = transformer.flush;
        if (flush !== undefined && typeof flush !== 'function') throw new _TypeError('transformer.flush must be a function');
        const readableType = transformer.readableType;
        if (readableType !== undefined) throw new _RangeError('Invalid readableType');
        const start = transformer.start;
        if (start !== undefined && typeof start !== 'function') throw new _TypeError('transformer.start must be a function');
        const transform = transformer.transform;
        if (transform !== undefined && typeof transform !== 'function') throw new _TypeError('transformer.transform must be a function');
        const writableType = transformer.writableType;
        if (writableType !== undefined) throw new _RangeError('Invalid writableType');

        const readableHWM = extractHighWaterMark(readableStrategyDict, 0);
        const readableSizeAlg = extractSizeAlgorithm(readableStrategyDict);
        const writableHWM = extractHighWaterMark(writableStrategyDict, 1);
        const writableSizeAlg = extractSizeAlgorithm(writableStrategyDict);

        const startCap = newPromiseCapability();
        const ts = initializeTransformStream(this, startCap.promise, writableHWM, writableSizeAlg, readableHWM, readableSizeAlg, rCtx);

        const ctrlObj = new TransformStreamDefaultController(INTERNAL);
        const transformAlgorithm = transform !== undefined
          ? chunk => promiseCall(transform, transformer, [chunk, ctrlObj])
          : chunk => {
            try {
              transformStreamDefaultControllerEnqueue(ts._controller, chunk);
              return promiseResolvedWith(undefined);
            } catch (e) {
              return promiseRejectedWith(e);
            }
          };
        const flushAlgorithm = flush !== undefined
          ? () => promiseCall(flush, transformer, [ctrlObj])
          : () => promiseResolvedWith(undefined);
        const cancelAlgorithm = cancel !== undefined
          ? reason => promiseCall(cancel, transformer, [reason])
          : () => promiseResolvedWith(undefined);

        setUpTransformStreamDefaultController(ts, ctrlObj, transformAlgorithm, flushAlgorithm, cancelAlgorithm);

        if (start !== undefined) {
          const startResult = _FunctionCall.call(start, transformer, ctrlObj);
          startCap.resolve(startResult);
        } else {
          startCap.resolve(undefined);
        }
      }
      get readable() {
        return getTS(this)._readableObj;
      }
      get writable() {
        return getTS(this)._writableObj;
      }
    }
    defineToStringTag(TransformStream, 'TransformStream');

      const classes = {
        ReadableStream,
        ReadableStreamDefaultReader,
        ReadableStreamBYOBReader,
        ReadableStreamDefaultController,
        ReadableByteStreamController,
        ReadableStreamBYOBRequest,
        WritableStream,
        WritableStreamDefaultWriter,
        WritableStreamDefaultController,
        TransformStream,
        TransformStreamDefaultController,
      };
      rCtx.ReadableStream = ReadableStream;
      rCtx.ReadableStreamDefaultReader = ReadableStreamDefaultReader;
      rCtx.ReadableStreamBYOBReader = ReadableStreamBYOBReader;
      rCtx.ReadableStreamDefaultController = ReadableStreamDefaultController;
      rCtx.ReadableByteStreamController = ReadableByteStreamController;
      rCtx.ReadableStreamBYOBRequest = ReadableStreamBYOBRequest;
      rCtx.WritableStream = WritableStream;
      rCtx.WritableStreamDefaultWriter = WritableStreamDefaultWriter;
      rCtx.WritableStreamDefaultController = WritableStreamDefaultController;
      rCtx.TransformStream = TransformStream;
      rCtx.TransformStreamDefaultController = TransformStreamDefaultController;

      if (rCtx.ObjectProto !== _Object.prototype) {
        const names = _Object.keys(classes);
        for (let i = 0; i < names.length; i++) {
          try {
            _setPrototypeOf(classes[names[i]].prototype, rCtx.ObjectProto);
          } catch (e) {}
        }
      }
      return classes;
    }

    mainRealmCtx = {
      global: targetGlobal,
      Object: _Object,
      ObjectProto: _Object.prototype,
      Promise: _Promise,
      TypeError: _TypeError,
      RangeError: _RangeError,
    };
    const mainClasses = createStreamClasses(mainRealmCtx);

    // Guard against prelude.js `installStreamDisturbedTracking` overwriting
    // prototype methods with 0-arg wrappers or calling `this.locked` before
    // brand-checking `this` (which breaks WebIDL `.length` and `pipeTo` brand
    // rejection semantics). Each one-shot setter restores a normal writable,
    // enumerable, configurable data property immediately when prelude wraps it.
    function installPreludeWrapGuard(proto, propName, wrapFn) {
      const orig = proto[propName];
      _defineProperty(proto, propName, {
        get() { return orig; },
        set(preludeFn) {
          const finalFn = wrapFn(preludeFn);
          _defineProperty(proto, propName, {
            value: finalFn,
            writable: true,
            enumerable: true,
            configurable: true,
          });
        },
        enumerable: true,
        configurable: true,
      });
    }
    installPreludeWrapGuard(mainClasses.ReadableStream.prototype, 'pipeTo', fn => ({
      pipeTo(destination, options = undefined) {
        if (!isRS(this)) {
          return promiseRejectedWith(new _TypeError('Illegal invocation: not a ReadableStream'));
        }
        return _FunctionApply.call(fn, this, arguments);
      },
    }).pipeTo);
    installPreludeWrapGuard(mainClasses.ReadableStream.prototype, 'pipeThrough', fn => ({
      pipeThrough(transform, options = undefined) {
        if (!isRS(this)) {
          throw new _TypeError('Illegal invocation: not a ReadableStream');
        }
        return _FunctionApply.call(fn, this, arguments);
      },
    }).pipeThrough);
    installPreludeWrapGuard(mainClasses.ReadableStream.prototype, 'cancel', fn => ({
      cancel(reason = undefined) {
        if (!isRS(this)) {
          return promiseRejectedWith(new _TypeError('Illegal invocation: not a ReadableStream'));
        }
        return _FunctionApply.call(fn, this, arguments);
      },
    }).cancel);
    installPreludeWrapGuard(mainClasses.ReadableStreamBYOBReader.prototype, 'read', fn => ({
      read(view, options = undefined) {
        return _FunctionApply.call(fn, this, arguments);
      },
    }).read);

    function makeStreamsForRealm(realm, realmFn) {
      const qs = makeQueuingStrategies(realm, realmFn);
      if (realm && realm !== targetGlobal) {
        const rObj = realm.Object || _Object;
        const rCtx = {
          global: realm,
          Object: rObj,
          ObjectProto: (rObj && rObj.prototype) || _Object.prototype,
          Promise: realm.Promise || _Promise,
          TypeError: realm.TypeError || _TypeError,
          RangeError: realm.RangeError || _RangeError,
        };
        const rClasses = createStreamClasses(rCtx);
        const names = _Object.keys(rClasses);
        for (let i = 0; i < names.length; i++) {
          const name = names[i];
          if (!_Object.prototype.hasOwnProperty.call(realm, name)) {
            try {
              _defineProperty(realm, name, {
                value: rClasses[name],
                writable: true,
                enumerable: false,
                configurable: true,
              });
            } catch (e) {}
          }
        }
      }
      return qs;
    }

    const { CountQueuingStrategy, ByteLengthQueuingStrategy } = makeQueuingStrategies(targetGlobal, null);

    return {
      ReadableStream: mainClasses.ReadableStream,
      ReadableStreamDefaultReader: mainClasses.ReadableStreamDefaultReader,
      ReadableStreamBYOBReader: mainClasses.ReadableStreamBYOBReader,
      ReadableStreamDefaultController: mainClasses.ReadableStreamDefaultController,
      ReadableByteStreamController: mainClasses.ReadableByteStreamController,
      ReadableStreamBYOBRequest: mainClasses.ReadableStreamBYOBRequest,
      WritableStream: mainClasses.WritableStream,
      WritableStreamDefaultWriter: mainClasses.WritableStreamDefaultWriter,
      WritableStreamDefaultController: mainClasses.WritableStreamDefaultController,
      TransformStream: mainClasses.TransformStream,
      TransformStreamDefaultController: mainClasses.TransformStreamDefaultController,
      CountQueuingStrategy,
      ByteLengthQueuingStrategy,
      makeQueuingStrategies: makeStreamsForRealm,
    };
  }

  rootGlobal.__installStreams = installStreams;
})(globalThis);
