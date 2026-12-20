// === if / else chains ===
function sign(n) {
  if (n > 0) return 'positive';
  else if (n < 0) return 'negative';
  else return 'zero';
}
console.log(sign(3), sign(-1), sign(0));

// === while / do-while ===
let i = 0;
while (i < 3) i++;
console.log(i);
do {
  i--;
} while (i > 0);
console.log(i);

// === for with break and continue ===
const out = [];
for (let k = 0; k < 10; k++) {
  if (k % 2) continue;
  if (k > 6) break;
  out.push(k);
}
console.log(out);

// === Labelled loops ===
const pairs = [];
outer: for (let a = 0; a < 3; a++) {
  for (let b = 0; b < 3; b++) {
    if (b === 2) continue outer;
    if (a === 2) break outer;
    pairs.push([a, b]);
  }
}
console.log(pairs);

// === switch with fallthrough and default ===
function describe(x) {
  switch (x) {
    case 1:
    case 2:
      return 'small';
    case 'a':
      return 'letter';
    default:
      return 'other';
  }
}
console.log(describe(1), describe(2), describe('a'), describe(null));

let fell = '';
switch (2) {
  case 1:
    fell += '1';
  case 2:
    fell += '2';
  case 3:
    fell += '3';
    break;
  case 4:
    fell += '4';
}
console.log(fell);

// === try / catch / finally ordering ===
function order() {
  const log = [];
  try {
    log.push('try');
    throw new Error('boom');
  } catch (e) {
    log.push('catch ' + e.message);
  } finally {
    log.push('finally');
  }
  return log;
}
console.log(order());

function returnThroughFinally() {
  try {
    return 'from try';
  } finally {
    console.log('finally runs before return');
  }
}
console.log(returnThroughFinally());

function breakThroughFinally() {
  const log = [];
  for (const x of [1, 2, 3]) {
    try {
      if (x === 2) break;
      log.push(x);
    } finally {
      log.push('f' + x);
    }
  }
  return log;
}
console.log(breakThroughFinally());

function nestedFinally() {
  const log = [];
  try {
    try {
      throw new Error('inner');
    } finally {
      log.push('inner finally');
    }
  } catch (e) {
    log.push('outer catch ' + e.message);
  }
  return log;
}
console.log(nestedFinally());

// === for-of over arrays, strings and for-in over objects ===
for (const pair of [['a', 1]]) {
  console.log(pair[0], pair[1]);
}
let chars = '';
for (const ch of 'héllo') chars += ch.toUpperCase();
console.log(chars);
const keys = [];
for (const key in { x: 1, y: 2 }) keys.push(key);
console.log(keys);

// === Comma, conditional and logical short-circuits ===
let evaluated = 0;
const value = (evaluated++, false) || (evaluated++, 0) || (evaluated++, 'third');
console.log(value, evaluated);
console.log(null ?? 'default', 0 ?? 'default', undefined?.x, null?.a.b.c);

// === finally: every exit runs it once, and its own completion wins ===
const finallyLog = [];
function fin_a() { try { return 1 } finally { finallyLog.push('a') } }
function fin_b() { try { return 1 } finally { return 2 } }
function fin_c() { try { throw new Error('x') } finally { finallyLog.push('c') } }
function fin_d() { for (const x of [1, 2, 3]) { try { if (x === 2) continue; if (x === 3) break; finallyLog.push('d' + x) } finally { finallyLog.push('fd' + x) } } return 'd' }
function fin_e() { outer: for (let i = 0; i < 3; i++) { for (let j = 0; j < 3; j++) { try { try { if (j === 1) continue outer; if (i === 2) break outer } finally { finallyLog.push('in' + i + j) } } finally { finallyLog.push('out' + i + j) } } } return 'e' }
function fin_f() { try { return 1 } finally { console.log('fin'); throw new Error('F') } }
function fin_g() { try { return 1 } finally { try { try { throw 2 } finally { finallyLog.push('g') } } catch {} } }
function fin_h() { let n = 0; while (true) { try { n++; if (n > 2) return n } finally { if (n < 5) continue } } }
function fin_i() { try { try { throw 1 } catch (e) { return 'c' + e } finally { finallyLog.push('i1') } } finally { finallyLog.push('i2') } }
function* finGen() { try { yield 1; yield 2 } finally { finallyLog.push('gen') } }
function fin_j() { const it = finGen(); it.next(); return it.return(9) }
function fin_k() { switch (1) { case 1: try { break } finally { finallyLog.push('k') } } return 'k' }
function fin_l() { try { return [1, 2, 3].map(x => { try { return x * 2 } finally { finallyLog.push('l' + x) } }) } finally { finallyLog.push('l') } }
console.log(fin_a(), fin_b(), fin_d(), fin_e(), fin_g(), fin_h(), fin_i(), JSON.stringify(fin_j()), fin_k(), fin_l());
try { fin_c() } catch (err) { console.log('c caught', err.message) }
try { fin_f() } catch (err) { console.log('f caught', err.message) }
async function fin_m() { try { await null; return 'm' } finally { finallyLog.push('m') } }
fin_m().then(v => { console.log(v); console.log(finallyLog.join(' ')) });
