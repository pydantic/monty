// === Construction ===
const bytes = new Uint8Array([1, 2, 300, -1, 1.7]);
console.log(bytes, bytes.length, bytes.byteLength, bytes.byteOffset, Uint8Array.BYTES_PER_ELEMENT);
console.log(new Uint8Array(3), new Uint8Array(), new Float64Array([1.5, NaN, -0]), new Int16Array([40000, -40000]));
console.log(new Uint8ClampedArray([300, -5, 1.5, 2.5, NaN]), new Int8Array([128, 255]), new Uint32Array([-1]), new Float32Array([0.1]));
console.log(new Uint8Array(new Set([5, 6])), new Uint8Array({ length: 2, 0: 9 }), new Uint16Array(new Uint8Array([7, 8])));
console.log(Uint8Array.from([1, 2], (x) => x * 10), Uint8Array.of(4, 5, 6), Int32Array.from('123'));

// === Indexing ===
const view = new Uint8Array(4);
view[0] = 255;
view[1] = 256;
view[2] = '7';
view[10] = 1;
console.log(view, view[10], view[-1], 0 in view, 10 in view, Object.keys(view), JSON.stringify(view));
console.log([...view], Array.from(view.entries()), [...view.keys()]);
for (const b of new Uint8Array([3, 4])) console.log(b);

// === Shared buffers ===
const buffer = new ArrayBuffer(8);
const u8 = new Uint8Array(buffer);
const u32 = new Uint32Array(buffer);
u32[0] = 0x01020304;
console.log(u8, u32, buffer, buffer.byteLength, ArrayBuffer.isView(u8), ArrayBuffer.isView(buffer));
const tail = new Uint8Array(buffer, 4, 2);
tail[0] = 42;
console.log(tail, u8[4], tail.byteOffset, u8.buffer === buffer, buffer.slice(4, 6));
const sub = u8.subarray(2, 5);
sub.fill(9);
console.log(sub, u8, u8.slice(1, 3), u8.slice(-2));

// === Methods ===
const nums = new Int16Array([5, -3, 8, 0, -3]);
console.log(nums.indexOf(-3), nums.lastIndexOf(-3), nums.includes(8), nums.indexOf(99), nums.at(-1), nums.join('|'), String(nums));
console.log(nums.map((x) => x * 2), nums.filter((x) => x > 0), nums.reduce((a, b) => a + b), nums.some((x) => x > 7), nums.every((x) => x > -5));
console.log(nums.find((x) => x < 0), nums.findIndex((x) => x === 0), new Int16Array(nums).sort(), new Int16Array(nums).sort((a, b) => b - a));
console.log(new Float64Array([3, NaN, -0, 0, -Infinity]).sort(), new Uint8Array([1, 2, 3, 4, 5]).copyWithin(0, 3), new Uint8Array([1, 2, 3]).reverse());
const target = new Uint8Array(5);
target.set([1, 2]);
target.set(new Uint8Array([7, 8]), 3);
console.log(target);
nums.forEach((x, i, arr) => { if (i === 0) console.log(x, i, arr === nums); });
console.log(Object.prototype.toString.call(u8), typeof u8, u8 instanceof Uint8Array, Array.isArray(u8));
console.log(new Uint8Array(200), new ArrayBuffer(60), new ArrayBuffer(101), new ArrayBuffer(0), { nested: new Uint8Array([1]) });

// === Errors ===
for (const make of [
  () => Uint8Array(2),
  () => new Uint8Array(-1),
  () => new ArrayBuffer(-1),
  () => new Uint16Array(new ArrayBuffer(3)),
  () => new Uint16Array(new ArrayBuffer(4), 1),
  () => new Uint8Array(new ArrayBuffer(4), 2, 5),
  () => new Uint8Array(2).set([1, 2, 3]),
  () => Uint8Array.prototype.fill.call([], 1),
  () => new Uint8Array(1).reduce((a, b) => a),
  () => new Uint8Array(0).reduce((a, b) => a),
]) {
  try {
    console.log(make());
  } catch (err) {
    console.log(err.constructor.name, err.message);
  }
}
