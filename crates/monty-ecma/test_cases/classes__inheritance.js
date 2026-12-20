// === Declarations, fields, methods, accessors and static members ===
class Point {
  static count = 0;
  tags = [];
  constructor(x, y) {
    this.x = x;
    this.y = y;
    Point.count++;
  }
  get length() {
    return Math.hypot(this.x, this.y);
  }
  set length(value) {
    const scale = value / this.length;
    this.x *= scale;
    this.y *= scale;
  }
  scale(factor) {
    return new Point(this.x * factor, this.y * factor);
  }
  static origin() {
    return new Point(0, 0);
  }
  toString() {
    return `(${this.x}, ${this.y})`;
  }
}
const p = new Point(3, 4);
console.log(p, p.length, String(p), p.scale(2), Point.origin(), Point.count, p.tags);
p.length = 10;
console.log(p.x, p.y, Object.keys(p), Object.getOwnPropertyNames(Point.prototype), Object.keys(Point));
console.log(typeof Point, Point.name, Point.length, Point.prototype.constructor === Point, p instanceof Point);
console.log(Object.getPrototypeOf(p) === Point.prototype, p.constructor === Point, p.hasOwnProperty('x'), 'length' in p);

// === Inheritance, super and new.target ===
class Animal {
  constructor(name) {
    this.name = name;
    this.kind = new.target.name;
  }
  speak() {
    return `${this.name} makes a sound`;
  }
  static create(name) {
    return new this(name);
  }
}
class Dog extends Animal {
  constructor(name) {
    super(name);
    this.tricks = [];
  }
  speak() {
    return super.speak() + ' (woof)';
  }
  static create(name) {
    const dog = super.create(name);
    dog.tricks.push('sit');
    return dog;
  }
}
class Puppy extends Dog {}
const puppy = new Puppy('Rex');
console.log(puppy, puppy.speak(), Dog.create('Fido'), Puppy.create('Bo').kind);
console.log(puppy instanceof Dog, puppy instanceof Animal, Object.getPrototypeOf(Puppy) === Dog, Puppy.name, Puppy.length);
console.log(Animal, Dog, Puppy, class {}, class extends Animal {}, (class Named {}).name);

// === Field initializers see this and the class; static blocks ===
class Config {
  static defaults = { verbose: false };
  static label = Config.name.toLowerCase();
  static {
    Config.ready = true;
    Config.initialized = Config.label + '!';
  }
  verbose = Config.defaults.verbose;
  doubled = this.compute();
  ['computed' + 1] = 'c';
  compute() {
    return 2;
  }
}
console.log(new Config(), Config.label, Config.ready, Config.initialized, Object.keys(Config));

// === Class expressions, computed and symbol members ===
const sym = Symbol('tagged');
const Expr = class Inner {
  static [sym]() {
    return 'symbol static';
  }
  [sym]() {
    return Inner.name;
  }
  static ['sta' + 'tic']() {
    return 'computed static';
  }
};
console.log(Expr.name, Expr[sym](), new Expr()[sym](), Expr.static(), typeof Inner);

// === Methods are not constructors; arrows keep this ===
class Counter {
  value = 0;
  increment = () => ++this.value;
  tick() {
    return [1, 2].map(() => this.value);
  }
}
const counter = new Counter();
const { increment } = counter;
increment();
increment();
console.log(counter.value, counter.tick());
try {
  new counter.tick();
} catch (err) {
  console.log(err.constructor.name, err.message);
}

// === Errors ===
const attempts = [
  () => Point(),
  () => {
    class Bad extends Animal {
      constructor() {
        this.x = 1;
      }
    }
    new Bad();
  },
  () => {
    class Bad extends Animal {
      constructor() {
        return 1;
      }
    }
    new Bad();
  },
  () => {
    class Bad extends Animal {
      constructor() {}
    }
    new Bad();
  },
  () => {
    class Bad extends Animal {
      constructor() {
        super('a');
        super('b');
      }
    }
    new Bad();
  },
  () => {
    class Bad extends 5 {}
  },
  () => {
    class Bad extends Animal {
      constructor() {
        return { replaced: true };
      }
    }
    console.log(new Bad());
  },
  () => {
    class Shape extends null {
      constructor() {
        return Object.create(Shape.prototype);
      }
    }
    console.log(Object.getPrototypeOf(Shape.prototype), new Shape() instanceof Shape);
  },
];
for (const attempt of attempts) {
  try {
    attempt();
    console.log('no error');
  } catch (err) {
    console.log(err.constructor.name + ': ' + err.message);
  }
}

// === Subclassing builtins ===
class MyError extends Error {
  constructor(message) {
    super(message);
    this.name = 'MyError';
  }
}
const myError = new MyError('custom');
console.log(myError instanceof MyError, myError instanceof Error, myError.message, myError.name, String(myError));
try {
  throw new MyError('thrown');
} catch (err) {
  console.log(err.constructor.name, err.message);
}

// === super in object literals ===
const base = {
  greet() {
    return 'base';
  },
};
const derived = {
  __proto__: base,
  greet() {
    return 'derived > ' + super.greet();
  },
};
console.log(derived.greet());

// === super in constructors, arrows and static arrows ===
class SuperBase { hi() { return 'base.hi' } static s() { return 'base.s' } }
class SuperChild extends SuperBase {
  constructor() { super(); this.k = super.hi() }
  m() { return [1].map(() => super.hi()) }
  static s() { return [1].map(() => super.s())[0] }
}
console.log(new SuperChild().k, new SuperChild().m(), SuperChild.s());

// === static fields can construct the class ===
class Singleton { side = 2; static unit = new Singleton() }
console.log(Singleton.unit.side);

// === a named class expression in a field ===
class Holder { x = class Named {} }
console.log(new Holder().x.name);

// === a class or function expression's own name is constant ===
const selfAssign = function h() { try { h = 1 } catch (e) { return e.constructor.name } };
const SelfClass = class Inner { static f() { try { Inner = 1 } catch (e) { return e.constructor.name } } };
console.log(selfAssign(), SelfClass.f());

// === super properties use the current this as receiver ===
class SuperP { constructor() { this.nodes = [1, 2]; this._v = 0; } get names() { return this.nodes.length; } get v() { return this._v; } set v(x) { this._v = x; } m() { return 'P.m:' + this.nodes.length; } }
class SuperB extends SuperP {}
class SuperI extends SuperB { get names() { const names = super.names; return names * 10; } }
console.log(new SuperI().names);
class SuperJ extends SuperP {
  get names() { return super.names + 1; }
  bump() { super.v = 5; super.v += 2; super.v++; ++super.v; const post = super.v--; return [post, this._v, super.v, Object.keys(this)]; }
  data() { super.fresh = 'on instance'; return [Object.hasOwn(this, 'fresh'), Object.hasOwn(SuperP.prototype, 'fresh')]; }
  logical() { super.v ||= 9; super.missing ??= 'filled'; super.v &&= 4; return [this._v, this.missing]; }
  computed() { const k = 'names'; return super[k] + super['m'](); }
  destructure() { [super.v] = [42]; ({ a: super.other } = { a: 'o' }); return [this._v, this.other]; }
  del() { try { delete super.v; } catch (e) { return e.constructor.name + ': ' + e.message; } }
}
const super_j = new SuperJ();
console.log(super_j.names, super_j.bump(), super_j.data(), super_j.logical(), super_j.computed(), super_j.destructure(), super_j.del());
const super_proto = { greet() { return 'hi ' + this.name; }, get who() { return this.name; } };
const super_obj = { __proto__: super_proto, name: 'obj', greet() { return super.greet() + '!'; }, get who() { return 'who:' + super.who; } };
console.log(super_obj.greet(), super_obj.who);
class SuperF { static s() { return 'static ' + this.name; } static get g() { return this.name; } }
class SuperG extends SuperF { static s() { return super.s(); } static get g() { return 'g:' + super.g; } }
console.log(SuperG.s(), SuperG.g);
class SuperFrozen { get x() { return 1; } }
class SuperFX extends SuperFrozen { setX() { 'use strict'; try { super.x = 2; } catch (e) { return e.constructor.name; } return 'no error'; } }
console.log(new SuperFX().setX());

// === a super key that throws releases the value being written ===
class SuperKeyBase { set v(x) {} }
class SuperKeyChild extends SuperKeyBase {
  w() { const bad = { toString() { throw new Error('key'); } }; try { super[bad] = { big: [1, 2, 3] }; } catch (e) { return e.message; } }
  r() { try { return super[{ toString() { throw new Error('rk'); } }]; } catch (e) { return e.message; } }
}
console.log(new SuperKeyChild().w(), new SuperKeyChild().r());
