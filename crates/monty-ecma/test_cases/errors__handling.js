// === Error construction ===
const e = new Error('plain');
console.log(e.message, e.name, e instanceof Error, String(e), e.toString(), Object.keys(e));
const t = new TypeError('typed');
console.log(t.name, t instanceof TypeError, t instanceof Error, t.constructor === TypeError, `${t}`);
console.log(new RangeError('r').name, new ReferenceError('f').name, new SyntaxError('s').name);
console.log(new EvalError('e').name, new URIError('u').name, Error('no new').message);
console.log(new Error().message === '', new Error(undefined).message, new Error(42).message);
const withCause = new Error('outer', { cause: 'inner' });
console.log(withCause.cause, 'cause' in new Error('x'));
const agg = new AggregateError([new Error('a'), new Error('b')], 'many');
console.log(agg.name, agg.message, agg.errors.length, agg.errors[1].message);

// === Throwing non-errors ===
for (const value of [42, 'str', null, undefined, { k: 1 }, [1, 2]]) {
  try {
    throw value;
  } catch (caught) {
    console.log(typeof caught, caught);
  }
}

// === Catch without binding and rethrow ===
function rethrow() {
  try {
    throw new Error('first');
  } catch {
    throw new Error('second');
  }
}
try {
  rethrow();
} catch (err) {
  console.log(err.message);
}

// === Errors from builtins ===
const attempts = [
  () => null.x,
  () => undefined[0],
  () => (void 0).call(),
  () => ({}).nope(),
  () => notDefined,
  () => new Array(-1),
  () => 'x'.repeat(-1),
  () => (1).toFixed(101),
  () => JSON.parse('{bad'),
  () => JSON.parse(''),
  () => Symbol() + '',
  () => BigInt,
  () => {
    const c = 1;
    c = 2;
  },
  () => null instanceof 5,
  () => 'a' in 'b',
  () => [].reduce((a, b) => a + b),
  () => ({}).x.y,
];
for (const attempt of attempts) {
  try {
    attempt();
    console.log('no error');
  } catch (err) {
    console.log(err.constructor.name + ': ' + err.message);
  }
}

// === Finally sees the exception path ===
function finallyOverridesReturn() {
  try {
    throw new Error('lost');
  } finally {
    return 'finally wins';
  }
}
console.log(finallyOverridesReturn());

// === Error.prototype.toString edge cases ===
const custom = new Error('msg');
custom.name = 'Custom';
console.log(String(custom));
custom.name = '';
console.log(String(custom));
custom.message = '';
console.log(String(custom), String(Object.assign(new Error(), { name: 'OnlyName' })));

// === error paths release what they hold (checked by the ref-count build) ===
const failures = [
  () => { Object.freeze({}).x = {} },
  () => { ({ set x(v) { throw new Error('setter') } }).x = {} },
  () => { null.x = {} },
  () => { const target = Object.freeze({}); target[{}] = {} },
  () => ({ toString() { throw new Error('key') } }) in {},
  () => { for (const x of { [Symbol.iterator]() { return { next() { return { get done() { throw new Error('done') } } } } } }) {} },
  () => Array.from([{}, {}, {}], (x, i) => { if (i === 1) throw new Error('map'); return {} }),
  () => Array.from({ length: 3, 0: {}, get 1() { throw new Error('index') }, 2: {} }),
  () => Object.values({ a: {}, get b() { throw new Error('values') }, c: {} }),
  () => Object.entries({ a: {}, get b() { throw new Error('entries') }, c: {} }),
  () => Object.assign({}, { a: {}, get b() { throw new Error('assign') }, c: {} }),
  () => JSON.parse('{"a":{"b":1},"c":[1]}', (k, v) => { if (k === 'b') throw new Error('reviver'); return v }),
  () => JSON.stringify({ a: { toJSON() { throw new Error('toJSON') } }, b: {} }),
  () => JSON.stringify([{}], () => { throw new Error('replacer') }),
];
for (const fail of failures) {
  try { fail(); console.log('no throw') } catch (e) { console.log(e.constructor.name, e.message.split('\n')[0]) }
}

// === Error.captureStackTrace ===
{
  class AppError extends Error { constructor(m) { super(m); this.name = 'AppError'; Error.captureStackTrace(this, AppError); } }
  const err = new AppError('boom');
  console.log(err.stack.split('\n')[0], Object.keys(err).includes('stack'), err instanceof AppError);
  const plain = {};
  Error.captureStackTrace(plain);
  console.log(typeof plain.stack, plain.stack.split('\n')[0]);
  try { Error.captureStackTrace(1); } catch (e) { console.log(e.constructor.name, e.message); }
}

// === Uncaught at the end ===
throw new TypeError('uncaught at top level');
