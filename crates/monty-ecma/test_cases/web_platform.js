// === atob / btoa ===
console.log(btoa('hello world'), btoa('héllo'), btoa(''), btoa(null), btoa(12));
console.log(atob('aGVsbG8gd29ybGQ='), atob(' aGVs bG8 '), atob('aGVsbG8'), atob(''), JSON.stringify(atob('6Q==')));
console.log(atob(btoa('round trip ÿ')) === 'round trip ÿ');
for (const [fn, input] of [[btoa, 'Ā'], [atob, 'a'], [atob, 'a$=='], [atob, 'aGVsbG8==='], [atob, 'é']]) {
  try {
    console.log(fn(input));
  } catch (err) {
    console.log(fn.name, err.name, err.message, err.code, err instanceof DOMException, err instanceof Error);
  }
}

// === DOMException ===
const plain = new DOMException('stopped', 'AbortError');
console.log(plain.name, plain.message, plain.code, plain instanceof Error, Object.prototype.toString.call(plain));
const fromOptions = new DOMException('late', { name: 'TimeoutError', cause: 'slow' });
console.log(fromOptions.name, fromOptions.code, fromOptions.cause, new DOMException().name, new DOMException().code);
console.log(new DOMException('x', 'CustomName').code, String(new DOMException('msg', 'NotFoundError')));

// === structuredClone ===
const shared = { tag: 'shared' };
const cyclic = { name: 'cyc' };
cyclic.self = cyclic;
const source = {
  num: 1, str: 's', bool: true, nil: null, undef: undefined, neg0: -0,
  date: new Date(0), re: /a+b/gi, arr: [1, , { deep: [2] }],
  map: new Map([['k', shared], [shared, 'v']]), set: new Set([1, shared]),
  bytes: new Uint8Array([1, 2, 3]), boxed: [new Number(3), new String('s'), new Boolean(false)],
  error: new RangeError('too far', { cause: shared }), custom: Object.assign(new Error('e'), { name: 'MyError' }),
  shared, again: shared, cyclic,
};
source.re.lastIndex = 2;
const copy = structuredClone(source);
console.log(copy !== source, copy.shared === copy.again, copy.shared !== shared, copy.cyclic.self === copy.cyclic);
console.log(copy.map.get('k') === copy.shared, copy.map.get(copy.shared), copy.set.has(copy.shared), copy.set.size);
console.log(copy.date instanceof Date, copy.date.getTime(), copy.re.source, copy.re.flags, copy.re.lastIndex);
console.log(1 in copy.arr, copy.arr.length, copy.arr[2].deep[0], copy.arr[2] !== source.arr[2], Object.is(copy.neg0, -0), 'undef' in copy);
console.log(copy.bytes instanceof Uint8Array, [...copy.bytes], copy.bytes.buffer !== source.bytes.buffer);
console.log(copy.boxed.map((b) => typeof b + ':' + b.valueOf()));
console.log(copy.error instanceof RangeError, copy.error.message, copy.error.cause === copy.shared, copy.custom.name, copy.custom instanceof Error);
class Point { constructor() { this.x = 1; } get double() { return this.x * 2; } }
const point = structuredClone(new Point());
console.log(point, point instanceof Point, Object.getPrototypeOf(point) === Object.prototype);
const buffer = new ArrayBuffer(4);
const views = structuredClone({ a: new Uint8Array(buffer), b: new Uint8Array(buffer, 2) });
views.a[2] = 9;
console.log(views.b[0], views.a.buffer === views.b.buffer, views.b.byteOffset);
console.log(structuredClone(5), structuredClone('text'), structuredClone(null), structuredClone([1, [2, [3]]]));
const getters = structuredClone({ get computed() { return 42; } });
console.log(Object.getOwnPropertyDescriptor(getters, 'computed').value);
for (const value of [() => 1, Symbol('s'), { method: function named() {} }, new WeakMap(), Promise.resolve(1), new URL('https://a.example'), new URLSearchParams('a=1')]) {
  try {
    structuredClone(value);
    console.log('cloned');
  } catch (err) {
    console.log(err.name, err.message, err.code);
  }
}

// === crypto ===
const uuid = crypto.randomUUID();
console.log(typeof uuid, uuid.length, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(uuid), uuid !== crypto.randomUUID());
const filled = new Uint32Array(16);
console.log(crypto.getRandomValues(filled) === filled, filled.some((n) => n !== 0));
const region = new Uint8Array(new ArrayBuffer(8), 4, 2);
crypto.getRandomValues(region);
console.log(new Uint8Array(region.buffer).slice(0, 4).every((b) => b === 0), new Uint8Array(region.buffer).slice(6).every((b) => b === 0));
for (const bad of [new Float64Array(2), new Uint8Array(65537), [1], undefined]) {
  try {
    crypto.getRandomValues(bad);
  } catch (err) {
    console.log(err.name, err.message);
  }
}
console.log(Object.prototype.toString.call(crypto), Object.prototype.toString.call(performance));

// === performance ===
const t0 = performance.now();
let spin = 0;
for (let i = 0; i < 1000; i++) spin += i;
const t1 = performance.now();
console.log(typeof t0, t1 >= t0, t0 >= 0, spin);

// === String.prototype.substr ===
console.log('hello world'.substr(-5, 3), 'abc'.substr(1), 'abc'.substr(5), 'abc'.substr(0, -1), 'abc'.substr(-10, 2), 'abc'.substr(1, Infinity));

// === console ===
console.table([{ a: 1, b: 'x' }, { a: 2, c: true }]);
console.table({ r1: { x: 1 }, r2: 5 });
console.table([[1, 2], [3]]);
console.table(new Map([['k', { v: 1 }], [2, 'two']]));
console.table(new Set(['s', 2]));
console.table([{ a: 1, b: 2 }], ['b']);
console.table(5);
console.table([{ nested: { deep: { x: 1 } }, arr: [1, 2, 3, 4, 5], obj3: { a: 1, b: 2, c: 3 } }]);
console.table([]);
console.table(['wide 😀 ü', 'plain']);
console.count();
console.count();
console.count('x');
console.countReset();
console.count();
console.group('Outer');
console.log('in 1');
console.group();
console.log('in 2\nline');
console.table([{ a: 1 }]);
console.groupEnd();
console.log({ a: 1, b: [1, 2] });
console.groupEnd();
console.groupEnd();
console.log('out');
console.dir({ a: { b: { c: { d: 1 } } } }, { depth: 0 });
console.dir({ a: { b: { c: { d: 1 } } } }, { depth: null });
console.dir('str');
console.assert(true, 'not shown');
console.assert(false, 'goes to stderr');
console.trace('to stderr');
console.time('t');
console.timeEnd('missing');
