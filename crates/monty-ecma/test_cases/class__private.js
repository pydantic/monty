// === private fields, methods and accessors ===
class Counter {
  #count = 0;
  static #instances = 0;
  #label;
  constructor(label) {
    this.#label = label;
    Counter.#instances++;
  }
  #bump(by) {
    this.#count += by;
    return this;
  }
  get #double() {
    return this.#count * 2;
  }
  set #double(value) {
    this.#count = value / 2;
  }
  increment() {
    return this.#bump(1);
  }
  describe() {
    return `${this.#label}: ${this.#count} (double ${this.#double})`;
  }
  setDouble(value) {
    this.#double = value;
    return this.#count;
  }
  static count() {
    return Counter.#instances;
  }
  static isCounter(value) {
    return #count in value;
  }
  static #secret() {
    return 'static private';
  }
  static reveal() {
    return this.#secret();
  }
  postfix() {
    const before = this.#count++;
    return [before, this.#count, ++this.#count];
  }
  logical() {
    this.#label ||= 'unused';
    this.#label &&= this.#label + '!';
    return this.#label;
  }
  method() {
    return this.#bump;
  }
}
const a = new Counter('a');
a.increment().increment();
console.log(a.describe(), a.setDouble(10), a.describe());
console.log(Counter.count(), new Counter('b') && Counter.count());
console.log(Counter.isCounter(a), Counter.isCounter({}), Counter.reveal());
console.log(a.postfix(), a.logical());
console.log(a.method() === new Counter('c').method(), a.method().name);

// === private members stay hidden ===
console.log(Object.keys(a), Object.getOwnPropertyNames(a), JSON.stringify(a), Object.getOwnPropertySymbols(a).length);
console.log(a, { ...a });
console.log(structuredClone(a));
const frozen = Object.freeze(new Counter('frozen'));
console.log(frozen.increment().describe(), Object.isFrozen(frozen));

// === brand checks ===
const errors = [
  () => Counter.prototype.describe.call({}),
  () => Counter.isCounter(1),
];
for (const fn of errors) {
  try {
    fn();
  } catch (err) {
    console.log(err.constructor.name, err.message);
  }
}
class ReadOnly {
  #m() {}
  get #only() {
    return 1;
  }
  set #writeOnly(v) {}
  assignMethod() {
    this.#m = 1;
  }
  assignGetter() {
    this.#only = 2;
  }
  readSetter() {
    return this.#writeOnly;
  }
}
for (const name of ['assignMethod', 'assignGetter', 'readSetter']) {
  try {
    new ReadOnly()[name]();
  } catch (err) {
    console.log(err.constructor.name, err.message);
  }
}

// === inheritance and the return override trick ===
class Base {
  constructor(target) {
    return target;
  }
}
class Stamper extends Base {
  #stamp = 'stamped';
  static stamp(object) {
    return object.#stamp;
  }
}
const plain = {};
new Stamper(plain);
console.log(Stamper.stamp(plain), Object.keys(plain));
const sealed = Object.preventExtensions({});
new Stamper(sealed);
console.log(Stamper.stamp(sealed));
try {
  new Stamper(plain);
} catch (err) {
  console.log(err.constructor.name, err.message);
}
class Animal {
  #name;
  constructor(name) {
    this.#name = name;
  }
  get name() {
    return this.#name;
  }
}
class Dog extends Animal {
  #tricks = [];
  learn(trick) {
    this.#tricks.push(trick);
    return this;
  }
  show() {
    return `${this.name} knows ${this.#tricks.join(', ')}`;
  }
}
console.log(new Dog('Rex').learn('sit').learn('roll').show());

// === each class evaluation gets fresh names ===
const make = () =>
  class {
    #x = 1;
    static read(o) {
      return o.#x;
    }
  };
const First = make();
const Second = make();
try {
  Second.read(new First());
} catch (err) {
  console.log(err.constructor.name, err.message);
}
console.log(First.read(new First()));

// === nested classes and closures ===
class Outer {
  #secret = 'outer';
  inner() {
    const self = this;
    return new (class {
      #hidden = 'inner';
      both() {
        return [self.#secret, this.#hidden];
      }
    })().both();
  }
  arrow() {
    return [1, 2].map((n) => `${this.#secret}${n}`);
  }
}
console.log(new Outer().inner(), new Outer().arrow());
console.log(class { static #x = 42; static get() { return this.#x; } }.get());
