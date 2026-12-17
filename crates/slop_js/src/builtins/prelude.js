// Built-ins written in JavaScript, run once when a runtime is created. They
// capture the intrinsics they use, so later changes to globals do not matter.
(function () {
  'use strict';
  const defineProperty = Object.defineProperty;
  const construct = Reflect.construct;
  const asyncIteratorSym = Symbol.asyncIterator;
  const iteratorSym = Symbol.iterator;
  const TypeErrorCtor = TypeError;
  const ObjectCtor = Object;
  const ArrayCtor = Array;
  const isConstructor = (f) => {
    if (typeof f !== 'function') return false;
    try {
      construct(function () {}, [], f);
      return true;
    } catch (e) {
      return false;
    }
  };
  const put = (A, k, v) => {
    defineProperty(A, k, { value: v, writable: true, enumerable: true, configurable: true });
  };
  const toLength = (v) => {
    const n = Math.trunc(+v) || 0;
    return n <= 0 ? 0 : Math.min(n, Number.MAX_SAFE_INTEGER);
  };

  // Array.fromAsync (ES2026 §23.1.2.2). The async body is wrapped in a plain
  // method so the built-in's [[Prototype]] is %Function.prototype%.
  const fromAsyncImpl = {
    async fromAsync(asyncItems) {
      const mapfn = arguments[1];
      const thisArg = arguments[2];
      const C = this;
      const mapping = mapfn !== undefined;
      if (mapping && typeof mapfn !== 'function') throw new TypeErrorCtor('Array.fromAsync: mapper is not a function');
      if (asyncItems == null) throw new TypeErrorCtor('Array.fromAsync requires an iterable or array-like object');
      const usingAsync = asyncItems[asyncIteratorSym];
      const usingSync = usingAsync == null ? asyncItems[iteratorSym] : undefined;
      if (usingAsync != null || usingSync != null) {
        const A = isConstructor(C) ? new C() : [];
        const source = usingAsync != null
          ? { [asyncIteratorSym]() { return usingAsync.call(asyncItems); } }
          : { [iteratorSym]() { return usingSync.call(asyncItems); } };
        let k = 0;
        for await (const v of source) {
          put(A, k, mapping ? await mapfn.call(thisArg, v, k) : v);
          k++;
        }
        A.length = k;
        return A;
      }
      const arrayLike = ObjectCtor(asyncItems);
      const len = toLength(arrayLike.length);
      const A = isConstructor(C) ? new C(len) : new ArrayCtor(len);
      for (let k = 0; k < len; k++) {
        const v = await arrayLike[k];
        put(A, k, mapping ? await mapfn.call(thisArg, v, k) : v);
      }
      A.length = len;
      return A;
    },
  }.fromAsync;
  const fromAsync = {
    fromAsync(asyncItems) {
      return Reflect.apply(fromAsyncImpl, this, arguments);
    },
  }.fromAsync;
  defineProperty(Array, 'fromAsync', { value: fromAsync, writable: true, enumerable: false, configurable: true });

  // DisposableStack and AsyncDisposableStack (ES2026 explicit resource
  // management). Resources are [value, method] pairs, disposed last first.
  const disposeSym = Symbol.dispose;
  const asyncDisposeSym = Symbol.asyncDispose;
  const toStringTagSym = Symbol.toStringTag;
  const SuppressedErrorCtor = SuppressedError;
  const apply = Reflect.apply;
  const ReferenceErrorCtor = ReferenceError;
  const call = (f, thisArg) => apply(f, thisArg, []);
  const isObject = (v) => (typeof v === 'object' && v !== null) || typeof v === 'function';
  const setPrototypeOf = Object.setPrototypeOf;
  const ObjectProto = Object.prototype;
  const notDisposable = (what) => new TypeErrorCtor('The value has no ' + what + ' method');
  const hidden = (o, k, v) => defineProperty(o, k, { value: v, writable: true, enumerable: false, configurable: true });

  class DisposableStack {
    #disposed = false;
    #stack = [];
    constructor() {
      if (new.target !== DisposableStack && getPrototypeOf(this) === ObjectProto && !isObject(new.target.prototype)) {
        setPrototypeOf(this, DisposableStackProto);
      }
    }
    #push(value, method) {
      const s = this.#stack;
      s[s.length] = [value, method];
    }
    #check() {
      if (this.#disposed) throw new ReferenceErrorCtor('DisposableStack already disposed');
    }
    get disposed() {
      return this.#disposed;
    }
    use(value) {
      this.#check();
      if (value !== null && value !== undefined) {
        if (!isObject(value)) throw new TypeErrorCtor('DisposableStack.prototype.use: value is not an object');
        const method = value[disposeSym];
        if (typeof method !== 'function') throw notDisposable('Symbol.dispose');
        this.#push(value, method);
      }
      return value;
    }
    adopt(value, onDispose) {
      this.#check();
      if (typeof onDispose !== 'function') throw new TypeErrorCtor('DisposableStack.prototype.adopt: onDispose is not a function');
      this.#push(undefined, () => { apply(onDispose, undefined, [value]); });
      return value;
    }
    defer(onDispose) {
      this.#check();
      if (typeof onDispose !== 'function') throw new TypeErrorCtor('DisposableStack.prototype.defer: onDispose is not a function');
      this.#push(undefined, onDispose);
    }
    move() {
      this.#check();
      const next = new DisposableStack();
      next.#stack = this.#stack;
      this.#stack = [];
      this.#disposed = true;
      return next;
    }
    dispose() {
      if (this.#disposed) return undefined;
      this.#disposed = true;
      const s = this.#stack;
      this.#stack = [];
      let failed = false;
      let error;
      for (let i = s.length - 1; i >= 0; i--) {
        try {
          call(s[i][1], s[i][0]);
        } catch (e) {
          error = failed ? new SuppressedErrorCtor(e, error) : e;
          failed = true;
        }
      }
      if (failed) throw error;
      return undefined;
    }
  }
  const DisposableStackProto = DisposableStack.prototype;
  hidden(DisposableStackProto, disposeSym, DisposableStackProto.dispose);
  defineProperty(DisposableStackProto, toStringTagSym, { value: 'DisposableStack', configurable: true });

  class AsyncDisposableStack {
    #disposed = false;
    #stack = [];
    constructor() {
      if (new.target !== AsyncDisposableStack && getPrototypeOf(this) === ObjectProto && !isObject(new.target.prototype)) {
        setPrototypeOf(this, AsyncDisposableStackProto);
      }
    }
    #push(value, method) {
      const s = this.#stack;
      s[s.length] = [value, method];
    }
    #check() {
      if (this.#disposed) throw new ReferenceErrorCtor('AsyncDisposableStack already disposed');
    }
    get disposed() {
      return this.#disposed;
    }
    use(value) {
      this.#check();
      if (value === null || value === undefined) {
        this.#push(undefined, undefined);
      } else {
        if (!isObject(value)) throw new TypeErrorCtor('AsyncDisposableStack.prototype.use: value is not an object');
        let method = value[asyncDisposeSym];
        if (method === undefined || method === null) {
          const sync = value[disposeSym];
          if (typeof sync !== 'function') throw notDisposable('Symbol.asyncDispose or Symbol.dispose');
          method = function () { call(sync, this); };
        } else if (typeof method !== 'function') {
          throw notDisposable('Symbol.asyncDispose');
        }
        this.#push(value, method);
      }
      return value;
    }
    adopt(value, onDispose) {
      this.#check();
      if (typeof onDispose !== 'function') throw new TypeErrorCtor('AsyncDisposableStack.prototype.adopt: onDispose is not a function');
      this.#push(undefined, () => apply(onDispose, undefined, [value]));
      return value;
    }
    defer(onDispose) {
      this.#check();
      if (typeof onDispose !== 'function') throw new TypeErrorCtor('AsyncDisposableStack.prototype.defer: onDispose is not a function');
      this.#push(undefined, onDispose);
    }
    move() {
      this.#check();
      const next = new AsyncDisposableStack();
      next.#stack = this.#stack;
      this.#stack = [];
      this.#disposed = true;
      return next;
    }
    async disposeAsync() {
      if (this.#disposed) return undefined;
      this.#disposed = true;
      const s = this.#stack;
      this.#stack = [];
      let failed = false;
      let error;
      let needsAwait = false;
      let hasAwaited = false;
      for (let i = s.length - 1; i >= 0; i--) {
        const method = s[i][1];
        if (method === undefined) {
          needsAwait = true;
          continue;
        }
        try {
          const r = call(method, s[i][0]);
          hasAwaited = true;
          await r;
        } catch (e) {
          error = failed ? new SuppressedErrorCtor(e, error) : e;
          failed = true;
        }
      }
      if (needsAwait && !hasAwaited) await undefined;
      if (failed) throw error;
      return undefined;
    }
  }
  const AsyncDisposableStackProto = AsyncDisposableStack.prototype;
  hidden(AsyncDisposableStackProto, asyncDisposeSym, AsyncDisposableStackProto.disposeAsync);
  defineProperty(AsyncDisposableStackProto, toStringTagSym, { value: 'AsyncDisposableStack', configurable: true });

  // %AsyncIteratorPrototype% [ @@asyncDispose ] ( ).
  const PromiseCtor = Promise;
  const promiseResolve = Promise.resolve;
  const promiseThen = Promise.prototype.then;
  const getPrototypeOf = Object.getPrototypeOf;
  const AsyncIteratorPrototype = getPrototypeOf(getPrototypeOf(async function* () {}.prototype));
  const asyncIterDispose = {
    [asyncDisposeSym]() {
      const O = this;
      return new PromiseCtor((resolve, reject) => {
        const ret = O.return;
        if (ret === undefined || ret === null) {
          resolve(undefined);
          return;
        }
        if (typeof ret !== 'function') throw new TypeErrorCtor('return is not a function');
        const wrapper = apply(promiseResolve, PromiseCtor, [apply(ret, O, [])]);
        apply(promiseThen, wrapper, [() => resolve(undefined), reject]);
      });
    },
  }[asyncDisposeSym];
  hidden(AsyncIteratorPrototype, asyncDisposeSym, asyncIterDispose);

  hidden(globalThis, 'DisposableStack', DisposableStack);
  hidden(globalThis, 'AsyncDisposableStack', AsyncDisposableStack);
})();
