// === logging proxy with Reflect ===
const log = [];
const target = { a: 1, b: 2 };
const logged = new Proxy(target, {
  get(t, key, receiver) {
    log.push('get ' + String(key));
    return Reflect.get(t, key, receiver);
  },
  set(t, key, value, receiver) {
    log.push('set ' + key + '=' + value);
    return Reflect.set(t, key, value, receiver);
  },
});
logged.a;
logged.c = 3;
console.log(log, target.c);

// === default values and validation ===
const withDefault = new Proxy({}, { get: (t, k) => (k in t ? t[k] : 'default') });
withDefault.x = 1;
console.log(withDefault.x, withDefault.missing);

const validated = new Proxy({}, {
  set(t, key, value) {
    if (typeof value !== 'number') throw new TypeError('not a number: ' + key);
    t[key] = value;
    return true;
  },
});
validated.age = 30;
try {
  validated.name = 'x';
} catch (e) {
  console.log(e.message);
}
console.log(validated.age);

// === strict-mode set returning false ===
const readOnly = new Proxy({}, { set: () => false });
try {
  (function () { 'use strict'; readOnly.x = 1; })();
} catch (e) {
  console.log(e.constructor.name, e.message);
}

// === has, deleteProperty, ownKeys ===
const hidden = new Proxy({ _secret: 1, visible: 2, other: 3 }, {
  has: (t, k) => !String(k).startsWith('_') && k in t,
  deleteProperty(t, k) {
    if (k === 'visible') return false;
    delete t[k];
    return true;
  },
  ownKeys: (t) => Reflect.ownKeys(t).filter((k) => !String(k).startsWith('_')),
});
console.log('_secret' in hidden, 'visible' in hidden);
console.log(Object.keys(hidden), Object.getOwnPropertyNames(hidden));
console.log(delete hidden.other, Object.keys(hidden));
try {
  (function () { 'use strict'; delete hidden.visible; })();
} catch (e) {
  console.log(e.message);
}
const forIn = [];
for (const k in hidden) forIn.push(k);
console.log(forIn, { ...hidden }, JSON.stringify(Object.assign({}, hidden)));

// === no traps forwards to the target ===
const plain = { n: 1 };
const forward = new Proxy(plain, {});
forward.m = 2;
console.log(plain, forward.n, 'm' in forward, Object.keys(forward));
console.log(forward);

// === apply and construct ===
function sum(a, b) {
  return a + b;
}
const doubled = new Proxy(sum, {
  apply: (t, thisArg, args) => t(...args) * 2,
});
console.log(doubled(1, 2), typeof doubled, doubled.call(null, 3, 4), doubled.apply(null, [5, 6]));
class Point {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
}
const Traced = new Proxy(Point, {
  construct(t, args, newTarget) {
    log.length = 0;
    log.push('new ' + args.join(','));
    return Reflect.construct(t, args, newTarget);
  },
});
const p = new Traced(1, 2);
console.log(p, p instanceof Point, log);
console.log(new (new Proxy(Point, {}))(3, 4));
try {
  new doubled();
} catch (e) {
  console.log(e.message);
}

// === arrays ===
const arrLog = [];
const arr = new Proxy([1, 2], {
  set(t, k, v) {
    arrLog.push(String(k));
    t[k] = v;
    return true;
  },
});
arr.push(3);
console.log(arrLog, arr.length, Array.isArray(arr), arr[2]);

// === prototype traps ===
const proto = { greet: () => 'hi' };
const protoProxy = new Proxy({}, { getPrototypeOf: () => proto });
console.log(Object.getPrototypeOf(protoProxy) === proto);
const inherits = Object.create(new Proxy({}, { get: (t, k) => 'from proxy ' + String(k) }));
console.log(inherits.anything);

// === revocable ===
const { proxy: rp, revoke } = Proxy.revocable({ v: 1 }, {});
console.log(rp.v);
revoke();
try {
  rp.v;
} catch (e) {
  console.log(e.constructor.name, e.message);
}
revoke();

// === constructor errors ===
for (const make of [() => Proxy({}, {}), () => new Proxy(1, {}), () => new Proxy({}, null)]) {
  try {
    make();
  } catch (e) {
    console.log(e.constructor.name, e.message);
  }
}

// === Reflect ===
const obj = { x: 1 };
console.log(Reflect.has(obj, 'x'), Reflect.ownKeys({ b: 1, [Symbol('s')]: 2, 1: 3 }), Reflect.ownKeys([1, 2]));
console.log(Reflect.defineProperty(obj, 'y', { value: 2 }), obj.y, Object.getOwnPropertyDescriptor(obj, 'y'));
console.log(Reflect.defineProperty(Object.freeze({}), 'z', { value: 1 }));
console.log(Reflect.deleteProperty(obj, 'x'), Reflect.deleteProperty(obj, 'y'), obj);
console.log(Reflect.set(Object.freeze({ a: 1 }), 'a', 2), Reflect.set({}, 'a', 2));
const getterObj = {
  get who() {
    return this.name;
  },
  set who(v) {
    this.name = v;
  },
};
console.log(Reflect.get(getterObj, 'who', { name: 'receiver' }));
const recv = {};
Reflect.set(getterObj, 'who', 'set via receiver', recv);
console.log(recv, Reflect.set({ a: 1 }, 'a', 5, recv), recv);
console.log(Reflect.getPrototypeOf([]) === Array.prototype, Reflect.setPrototypeOf({}, null), Reflect.setPrototypeOf(Object.preventExtensions({}), {}));
const ext = {};
console.log(Reflect.isExtensible(ext), Reflect.preventExtensions(ext), Reflect.isExtensible(ext));
console.log(Reflect.apply(Math.max, null, [1, 3, 2]), Reflect.construct(Date, [0]).getTime());
class Base {
  constructor() {
    this.kind = new.target.name;
  }
}
class Derived extends Base {}
console.log(Reflect.construct(Base, [], Derived).kind, Reflect.construct(Base, [], Derived) instanceof Derived);
console.log(Reflect.getOwnPropertyDescriptor({ q: 1 }, 'q'), Object.prototype.toString.call(Reflect), String(Reflect));
for (const bad of [() => Reflect.get(1, 'a'), () => Reflect.ownKeys(null), () => Reflect.construct(() => {}, []), () => Reflect.apply(Math.max, null)]) {
  try {
    bad();
  } catch (e) {
    console.log(e.constructor.name, e.message);
  }
}

// === descriptor and define traps ===
const described = new Proxy({}, {
  getOwnPropertyDescriptor: (t, k) => ({ value: 'v-' + k, writable: true, enumerable: true, configurable: true }),
  ownKeys: () => ['p', 'q'],
  defineProperty(t, k, d) {
    log.push('define ' + k + ' ' + JSON.stringify(d));
    return Reflect.defineProperty(t, k, d);
  },
});
log.length = 0;
console.log(Object.keys(described), Object.getOwnPropertyDescriptor(described, 'p'), Object.hasOwn(described, 'p'));
Object.defineProperty(described, 'r', { value: 1, enumerable: true });
const setter = new Proxy({}, { defineProperty(t, k, d) { log.push('receiver define ' + k + ' ' + JSON.stringify(d)); return Reflect.defineProperty(t, k, d); } });
setter.fresh = 1;
console.log(log);

// === array methods through traps ===
const reads = [];
const watched = new Proxy([3, 1, 2], {
  get(t, k, r) {
    if (typeof k === 'string') reads.push(k);
    return Reflect.get(t, k, r);
  },
});
console.log(watched.join('-'), reads);
console.log(watched.map((x) => x * 2), watched.includes(2), watched.slice(1));
const sorted = new Proxy([3, 1, 2], {});
console.log(sorted.sort() === sorted, [...sorted], sorted.pop(), sorted.length, sorted.reverse());
const spliced = new Proxy([1, 2, 3, 4], {});
console.log(spliced.splice(1, 2), [...spliced], JSON.stringify(spliced), Array.from(spliced));

// === proxy as a prototype and in a class ===
class Model {
  constructor() {
    return new Proxy(this, { get: (t, k, r) => (k in t ? Reflect.get(t, k, r) : `<${String(k)}>`) });
  }
  hello() {
    return 'hello';
  }
}
const model = new Model();
console.log(model.hello(), model.missing, model instanceof Model);

// === traps that throw, and non-callable traps ===
const throwing = new Proxy({}, { get() { throw new Error('trap failed'); } });
try {
  throwing.x;
} catch (e) {
  console.log(e.message);
}
try {
  new Proxy({}, { get: 1 }).x;
} catch (e) {
  console.log(e.constructor.name);
}
console.log(typeof new Proxy({}, {}), typeof new Proxy(() => {}, {}), Object.prototype.toString.call(new Proxy([], {})));

// === a long chain of proxies throws instead of exhausting the stack ===
let chain = { deep: true };
for (let i = 0; i < 100000; i++) chain = new Proxy(chain, {});
try {
  chain.deep;
} catch (e) {
  console.log(e.constructor.name, e.message);
}
