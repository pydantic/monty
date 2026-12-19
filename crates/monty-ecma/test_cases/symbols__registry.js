// === Symbol.for ===
const a = Symbol.for('app.key');
console.log(a === Symbol.for('app.key'), a === Symbol('app.key'), a.description, String(a));
console.log(Symbol.for() === Symbol.for('undefined'), Symbol.for(12).description, Symbol.for.length, Symbol.for.name);

// === Symbol.keyFor ===
console.log(Symbol.keyFor(a), Symbol.keyFor(Symbol('local')), Symbol.keyFor(Symbol.iterator), Symbol.keyFor(Symbol.for('')));
for (const bad of [1, 'x', undefined, {}]) {
  try {
    Symbol.keyFor(bad);
  } catch (err) {
    console.log(err.constructor.name, err.message);
  }
}

// === Registered symbols as keys ===
const tag = Symbol.for('react.element');
const element = { $$typeof: tag };
console.log(element.$$typeof === Symbol.for('react.element'), { [Symbol.for('k')]: 1 }[Symbol.for('k')]);
console.log(a, [Symbol.for('in.array')]);
