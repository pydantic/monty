// === Construction ===
console.log([], [1, 2, 3], new Array(3), new Array(1, 2), Array.of(7), Array.from('abc'), Array.from([1, 2], (x) => x * 2));
console.log(Array.isArray([]), Array.isArray({ length: 0 }), Array.from({ length: 3 }, (_, i) => i), [1, 2, 3].length);

// === Mutation ===
const a = [1, 2, 3];
console.log(a.push(4, 5), a, a.pop(), a.shift(), a.unshift(0), a, a.splice(1, 2), a, a.splice(1, 0, 'x', 'y'), a);
console.log(a.reverse(), a.fill(0, 1, 3), [3, 1, 2].sort(), [10, 9, 1].sort(), [10, 9, 1].sort((x, y) => x - y));
console.log(['b', undefined, 'a', , 'c'].sort(), [3, 1, 2].sort((x, y) => y - x));
a.length = 2;
console.log(a, a.length);
a[5] = 'far';
console.log(a, a.length);

// === Access ===
const b = [10, 20, 30, 40];
console.log(b[0], b[-1], b[10], b.at(-1), b.at(1), b.at(10), b.indexOf(30), b.indexOf(99), b.lastIndexOf(10));
console.log(b.includes(20), b.includes('20'), [NaN].includes(NaN), [NaN].indexOf(NaN), b.slice(1, 3), b.slice(-2), b.slice());
console.log(b.join(), b.join('-'), b.join(''), [null, undefined, 1].join(), [[1, 2], [3]].join(';'), b.toString(), String(b));

// === Iteration ===
console.log(b.map((x) => x / 10), b.filter((x) => x > 15), b.find((x) => x > 15), b.findIndex((x) => x > 15));
console.log(b.findLast((x) => x < 35), b.findLastIndex((x) => x < 35), b.some((x) => x > 35), b.every((x) => x > 5));
console.log(b.reduce((s, x) => s + x), b.reduce((s, x) => s + x, 100), b.reduceRight((s, x) => s + '|' + x));
const seen = [];
b.forEach((x, i, arr) => seen.push([x, i, arr.length]));
console.log(seen);
console.log([1, [2, [3, [4]]]].flat(), [1, [2, [3, [4]]]].flat(Infinity), [1, 2].flatMap((x) => [x, x * 10]));
console.log([1, 2].concat(3, [4, 5], [[6]]), [...b.keys()], [...b.entries()], [...b.values()]);
console.log(Array.from(b.entries()).map((e) => e[0] * e[1]));

// === Holes ===
const holes = [1, , 3];
console.log(holes, holes.length, 1 in holes, holes.map((x) => x * 2), holes.indexOf(undefined), holes.includes(undefined));
console.log(holes.filter(() => true), Object.keys(holes), holes.join('-'), JSON.stringify(holes));

// === Nested and shared references ===
const shared = [1];
const nested = [shared, shared];
nested[0].push(2);
console.log(nested, nested[0] === nested[1]);

// === Destructive callbacks ===
const grow = [1, 2, 3];
const visited = [];
grow.forEach((x) => {
  visited.push(x);
  if (x === 1) grow.push(99);
});
console.log(visited, grow);

// === Array-likes and spread of strings ===
console.log([...'héy'], Array.from({ 0: 'a', 1: 'b', length: 2 }), Math.max(...[1, 5, 3]), [...[1, 2], ...[]]);

// === Errors ===
try {
  [].reduce((x) => x);
} catch (err) {
  console.log(err.constructor.name, err.message);
}
try {
  [1].map(5);
} catch (err) {
  console.log(err.constructor.name, err.message);
}
try {
  const arr = [];
  arr.length = -1;
} catch (err) {
  console.log(err.constructor.name, err.message);
}

// === Copying methods and copyWithin ===
const base = [3, 1, , 2];
console.log(base.toSorted(), base.toReversed(), base.toSpliced(1, 2, 'a', 'b'), base.toSpliced(1), base.toSpliced(), base.with(0, 'x'), base.with(-1, 'y'), base);
console.log([3, 1, 2].toSorted((a, b) => b - a), ['b', undefined, 'a'].toSorted(), [1, 2, 3, 4, 5].copyWithin(0, 3), [1, 2, 3, 4, 5].copyWithin(1, 0, 2), [1, 2, 3, 4, 5].copyWithin(-2, -4, -3));
for (const attempt of [() => [1, 2].with(2, 0), () => [1, 2].with(-3, 0), () => [1].toSorted(5)]) {
  try {
    console.log(attempt());
  } catch (err) {
    console.log(err.constructor.name + ': ' + err.message);
  }
}

// === Index arguments that shrink the array ===
const shrinking = (arr) => ({
  valueOf() {
    arr.length = 1;
    return 0;
  },
});
const filled = [1, 2, 3, 4, 5];
console.log(filled.fill(0, shrinking(filled), 5));
const gapped = [1, 2, 3, 4, 5];
console.log(gapped.fill(0, 3, shrinking(gapped)), gapped.fill(7, shrinking(gapped), 5));
const withed = [1, 2, 3, 4, 5];
console.log(withed.with(shrinking(withed), 9));
const toSpliced = [1, 2, 3, 4, 5];
console.log(toSpliced.toSpliced(shrinking(toSpliced), 2, 'x'));

// === a throwing comparator leaves the array as it was ===
const unsorted = [3, 1, 2];
try { unsorted.sort(() => { throw new Error('x') }) } catch {}
console.log(unsorted);

// === reading methods accept array-likes ===
{
const like = { length: 3, 0: 'a', 1: 'b', 2: 'c' };
const ap = Array.prototype;
console.log(ap.slice.call(like, 1), ap.map.call(like, s => s.toUpperCase()), ap.join.call(like, '-'), ap.indexOf.call(like, 'b'));
console.log(ap.filter.call('hello', c => c !== 'l').join(''), ap.reduce.call('abc', (acc, c) => c + acc, ''), ap.includes.call({ length: 1, 0: NaN }, NaN));
console.log(ap.some.call(like, s => s === 'c'), ap.every.call(like, s => s < 'd'), ap.find.call(like, s => s > 'a'), ap.at.call(like, -1));
console.log((function () { return ap.slice.call(arguments, 1); })(1, 2, 3), [...ap.entries.call(like)], ap.toReversed.call(like));
try { ap.map.call({ get length() { throw new Error('length getter'); } }, x => x); } catch (err) { console.log(err.message); }
try { ap.map.call({ length: 1, get 0() { throw new Error('element getter'); } }, x => x); } catch (err) { console.log(err.message); }
try { ap.map.call(like, () => { throw new Error('callback'); }); } catch (err) { console.log(err.message); }
}
