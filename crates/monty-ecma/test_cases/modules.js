// === Named, default and namespace imports ===
import multiply, { add, counter, increment, Point, version, renamed } from './modules/math.mjs';
import * as math from './modules/math.mjs';
import greet, { shout as loud } from './modules/greet.mts';
import './modules/side_effect.mjs';
import './modules/side_effect.mjs';
import { describeA, a } from './modules/cycle_a.mjs';
import { later } from './modules/cycle_b.mjs';
import { value, sum, times, shout, maths, mathVersion } from './modules/reexport.mjs';
import * as reexport from './modules/reexport.mjs';

console.log(add(2, 3), multiply(4, 5), version, renamed, new Point(1, 2));
console.log(greet('world'), loud('quiet'));
console.log(globalThis.sideEffects);

// === Live bindings ===
console.log(counter, math.counter);
increment();
increment();
console.log(counter, math.counter);
const read = () => counter;
increment();
console.log(read());

// === Cycles ===
console.log(a, describeA(), later());

// === Re-exports ===
console.log(value, sum(1, 1), times(2, 3), shout('re'), maths === math, mathVersion);
console.log(Object.keys(reexport));

// === Namespace objects ===
console.log(Object.keys(math), 'add' in math, 'nope' in math, math.nope);
console.log(math[Symbol.toStringTag], Object.prototype.toString.call(math), Object.getPrototypeOf(math));
console.log(math.default === multiply, Object.isExtensible(math), typeof math);
console.log(math);
for (const attempt of [
  () => {
    math.counter = 1;
  },
  () => {
    math.added = 1;
  },
  () => delete math.add,
  () => {
    counter = 5;
  },
]) {
  try {
    attempt();
    console.log('no error');
  } catch (err) {
    console.log(err.constructor.name, err.message);
  }
}

// === Dynamic import ===
const dynamic = import('./modules/math.mjs');
console.log(dynamic instanceof Promise, (await dynamic) === math);
const fresh = await import('./modules/dynamic.mjs');
console.log(fresh.loadedLate, fresh.usesMath, Object.keys(fresh));
for (const specifier of ['./modules/missing.mjs', 'some-package', './modules/throws.mjs', './modules/syntax_error.mjs']) {
  try {
    await import(specifier);
    console.log('imported', specifier);
  } catch (err) {
    const message = err.message.split(' imported from')[0];
    // oxc words syntax errors differently from V8
    // the file name alone, from a POSIX or a Windows path
    const name = message.slice(Math.max(message.lastIndexOf('/'), message.lastIndexOf('\\')) + 1);
    const shown = err instanceof SyntaxError ? '' : name;
    console.log(err.constructor.name, err.code, shown);
  }
}
const rejection = import('./modules/missing.mjs');
console.log(rejection instanceof Promise);
await rejection.catch((err) => console.log('caught', err.code));
