// === indirect eval: global scope, completion value ===
const indirect = eval;
console.log(indirect('1 + 2'), indirect('let a = 5; a * 2'), indirect('"x"; 1; "last"'), indirect(42), indirect());
const obj = {};
console.log(indirect(obj) === obj, typeof eval, eval.length, eval.name);
globalThis.shared = 'on globalThis';
console.log(indirect('shared'), (0, eval)('typeof shared'), globalThis.eval('shared.length'));

// === var and function declarations become globals; let and const stay local ===
indirect('var fromEval = 1; function fnFromEval() { return "hoisted"; } let localLet = 2; const localConst = 3;');
console.log(globalThis.fromEval, globalThis.fnFromEval(), typeof localLet, typeof localConst);
indirect('var counter = (typeof counter === "number" ? counter : 0) + 1');
indirect('var counter = counter + 1');
console.log(globalThis.counter);

// === errors ===
// parser messages come from oxc, so only the class is compared for those
for (const source of ['1 +', 'let q = 1; let q = 2;']) {
  try {
    indirect(source);
  } catch (e) {
    console.log(e.constructor.name);
  }
}
for (const source of ['import x from "y"', 'await 1', 'throw new RangeError("from eval")']) {
  try {
    indirect(source);
  } catch (e) {
    console.log(e.constructor.name, e.message);
  }
}

// === new Function ===
const add = new Function('a', 'b', 'return a + b');
console.log(add(2, 3), add.name, add.length, typeof add, add instanceof Function);
console.log(Function('return 7')(), new Function()(), Function('a, b', 'c', 'return [a, b, c]')(1, 2, 3));
console.log(add.toString());
console.log(new Function('x', 'return x * 2').call(null, 21), new Function('...rest', 'return rest.length')(1, 2, 3));
console.log(Function('return typeof shared + " " + typeof globalThis')());
const makeCounter = new Function('let n = 0; return () => ++n;');
const tick = makeCounter();
tick();
console.log(tick(), new Function('a = 5', '{ b } = {}', 'return [a, b]')());
for (const args of [['a){', '}'], ['return (']]) {
  try {
    Function(...args);
  } catch (e) {
    console.log(e.constructor.name);
  }
}
try {
  Function('throw new TypeError("thrown inside")')();
} catch (e) {
  console.log(e.constructor.name, e.message);
}

// === sloppy-mode this in compiled functions ===
const root = Function('return this')();
console.log(root === globalThis, Function('return function () { return this; }')()() === globalThis);
const holder = { m: Function('return this') };
console.log(holder.m() === holder, Function('"use strict"; return this')(), indirect('(function () { return this; })')() === globalThis);
// lodash's global detection
const freeGlobal = typeof global == 'object' && global && global.Object === Object && global;
const freeSelf = typeof self == 'object' && self && self.Object === Object && self;
console.log((freeGlobal || freeSelf || Function('return this')()).Math === Math);

// === AsyncFunction and GeneratorFunction ===
const AsyncFunction = (async function () {}).constructor;
const GeneratorFunction = function* () {}.constructor;
const asyncDouble = new AsyncFunction('x', 'return (await x) * 2');
asyncDouble(Promise.resolve(21)).then((v) => console.log('async', v, asyncDouble instanceof AsyncFunction));
const range = new GeneratorFunction('n', 'for (let i = 0; i < n; i++) yield i;');
console.log([...range(4)], Object.getPrototypeOf(range) === GeneratorFunction.prototype);

// === templates compiled to functions ===
function compileTemplate(text) {
  const body = 'return ' + JSON.stringify(text).replace(/\{\{(\w+)\}\}/g, '" + data.$1 + "') + ';';
  return new Function('data', body);
}
console.log(compileTemplate('Hello {{name}}, you are {{age}}')({ name: 'Ada', age: 36 }));
