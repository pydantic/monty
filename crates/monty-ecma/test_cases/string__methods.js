// === Basics ===
const s = 'Hello, World';
console.log(s.length, s[0], s[100], s.charAt(4), s.charAt(100), s.charCodeAt(0), s.charCodeAt(100), s.codePointAt(0));
console.log(s.at(-1), s.at(0), s.at(100), 'é'.length, '😀'.length, '😀'.codePointAt(0), '😀'.charCodeAt(1), [...'a😀b'].length);

// === Searching ===
console.log(s.indexOf('o'), s.indexOf('o', 5), s.indexOf('z'), s.lastIndexOf('o'), s.lastIndexOf('o', 5), s.indexOf(''));
console.log(s.includes('World'), s.includes('world'), s.startsWith('Hell'), s.startsWith('ell', 1), s.endsWith('ld'), s.endsWith('Hello', 5));

// === Slicing ===
console.log(s.slice(7), s.slice(-5), s.slice(2, 4), s.slice(4, 2), s.substring(2, 4), s.substring(4, 2), s.substring(-3, 2));
console.log(s.split(', '), s.split(''), s.split(), s.split('l', 2), 'a,b,,c'.split(','), ''.split(','), ''.split(''));

// === Case and whitespace ===
console.log(s.toUpperCase(), s.toLowerCase(), 'ß'.toUpperCase(), '  pad  '.trim() + '|', '  pad  '.trimStart() + '|', '  pad  '.trimEnd() + '|');
console.log('\t\n x  '.trim().length, 'İ'.toLowerCase().length);

// === Building ===
console.log('ab'.repeat(3), 'ab'.repeat(0), '5'.padStart(3, '0'), '5'.padEnd(3), 'abc'.padStart(6, '12'), 'abc'.padStart(2, 'x'));
console.log('a'.concat('b', 1, null), 'x' + 1 + 2, 1 + 2 + 'x', `${'nested ' + `${1 + 1}`}`);

// === Replacing ===
console.log('aaa'.replace('a', 'b'), 'aaa'.replaceAll('a', 'b'), 'abc'.replace('b', '[$&]'), 'abc'.replace('b', "$`|$'"), 'a$b'.replace('$', '$$'));
console.log('a-b-c'.replace('-', (m, i) => `(${m}@${i})`), 'xyz'.replace('', '^'), 'aaa'.replaceAll('', '.'));

// === Comparison ===
console.log('a' < 'b', 'a' < 'B', 'abc'.localeCompare('abd'), 'b'.localeCompare('a'), 'a'.localeCompare('a'));

// === Conversions ===
console.log(String.fromCharCode(72, 105), String.fromCharCode(0x1f600), 'A'.codePointAt(), String(Symbol('d')), new String('boxed').length);
console.log(typeof new String('x'), new String('x') == 'x', new String('x') === 'x', 'x'.toString(), 'x'.valueOf());
console.log('abc'.split('').reverse().join(''), [...'abc'].map((c) => c.charCodeAt(0)));

// === Iteration ===
for (const ch of 'hi') console.log(ch);
console.log([...'ab'], Array.from('ab').length);

// === Errors ===
for (const attempt of [() => 'x'.repeat(-1), () => 'x'.repeat(Infinity), () => null.length, () => 'a'.foo()]) {
  try {
    attempt();
  } catch (err) {
    console.log(err.constructor.name, err.message);
  }
}

// === normalize ===
const composed = 'é';
const decomposed = 'é';
console.log(composed === decomposed, composed.normalize() === decomposed.normalize(), decomposed.normalize('NFC').length, composed.normalize('NFD').length, 'ﬁ'.normalize('NFKC'), 'ﬁ'.normalize('NFKD'), 'ﬁ'.normalize(), 'abc'.normalize('NFKD'));
console.log([...'한글'.normalize('NFD')].length, '한글'.normalize('NFD').normalize('NFC') === '한글', 'ẛ̣'.normalize('NFKC').length, ''.normalize());
try {
  'a'.normalize('nfc');
} catch (err) {
  console.log(err.constructor.name + ': ' + err.message);
}

// === Appending in a loop ===
// `s += x` on an unshared string appends in place; every alias must keep its value
let built = '';
for (let i = 0; i < 100000; i++) built += 'ab';
console.log(built.length, built.slice(0, 6), built.slice(-4));
let script = 'x';
const before = script;
script += 'y';
script = script + 'z';
console.log(script, before);
let looped = '';
const snapshots = [];
for (let i = 0; i < 4; i++) {
  looped += i;
  snapshots.push(looped);
}
console.log(snapshots.join(','), looped);
let doubled = 'ab';
doubled += doubled;
doubled += doubled;
console.log(doubled);
let chained = 'c';
let other = (chained += 'd');
chained += 'e';
console.log(chained, other);
let wide = 'caf' + 'é';
wide += '€';
wide += 'x';
console.log(wide, wide.length, wide.charCodeAt(3), wide.charCodeAt(4));
let mixed = 'n' + 1;
mixed += 2;
mixed += true;
mixed += null;
mixed += undefined;
mixed += { toString: () => '!' };
console.log(mixed);
function append(times) {
  let local = '' + times;
  for (let i = 0; i < times; i++) local += '.';
  return local;
}
console.log(append(5));
function closure() {
  let captured = 'k';
  const read = () => captured;
  captured += 'l';
  const seen = read();
  captured += 'm';
  return seen + '/' + read();
}
console.log(closure());
const holder = { s: 'p' };
holder.s += 'q';
console.log(holder.s);

// === fromCodePoint, String.raw, Annex B aliases ===
console.log(String.fromCodePoint(65, 0x1f600, 0xd800).length, String.fromCodePoint(0x1f600), String.raw({ raw: ['x', 'y', 'z'] }, 1, 2, 3));
try { String.fromCodePoint(1.5) } catch (e) { console.log(e.constructor.name, e.message) }
console.log(' a '.trimLeft() + '|', ' a '.trimRight() + '|', String.prototype.trimLeft === String.prototype.trimStart, String.prototype.trimLeft.name, 'abc'.toLocaleUpperCase(), 'ABC'.toLocaleLowerCase());

// === tagged templates ===
function tagShow(strings, ...values) { return JSON.stringify({ strings, raw: strings.raw, values, frozen: Object.isFrozen(strings) && Object.isFrozen(strings.raw) }) }
console.log(tagShow`a${1}b${2 + 2}c`);
console.log(tagShow``, tagShow`x`, tagShow`\n${'y'}\x41`);
console.log(String.raw`a\n${1 + 1}b\\`);
const fmtObj = { prefix: '>', fmt(s, v) { return this.prefix + s[0] + v + s[1] } };
console.log(fmtObj.fmt`hello ${'world'}!`);
console.log(tagShow`\unicode ${1}`);
function siteOf(s) { return s }
const sites = [1, 2].map(() => siteOf`same`); console.log(sites[0] === sites[1], sites[0].length, Object.keys(sites[0]));

// === case mapping keeps lone surrogates and final sigma ===
const lone = String.fromCharCode(0xd800);
console.log((lone + 'a').toUpperCase().charCodeAt(0), ('A' + lone).toLowerCase().length, 'ΟΔΟΣ'.toLowerCase(), 'straße'.toUpperCase());
