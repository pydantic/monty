// === TextEncoder ===
const encoder = new TextEncoder();
const lone = String.fromCharCode(0xd800) + 'x';
console.log(encoder, encoder.encoding, encoder.encode('héllo €𝄞'), encoder.encode(), encoder.encode(42), encoder.encode(lone));
console.log(Object.prototype.toString.call(encoder), String(encoder), TextEncoder.length, TextDecoder.length);
const dest = new Uint8Array(5);
console.log(encoder.encodeInto('a€b', dest), dest, encoder.encodeInto('𝄞𝄞', new Uint8Array(6)), encoder.encodeInto('', new Uint8Array(1)));

// === TextDecoder ===
const decoder = new TextDecoder();
console.log(decoder, decoder.encoding, decoder.fatal, decoder.ignoreBOM);
console.log(decoder.decode(encoder.encode('héllo €𝄞')), decoder.decode(), decoder.decode(new Uint8Array([0xef, 0xbb, 0xbf, 0x68, 0x69])).length);
console.log(new TextDecoder('utf-8', { ignoreBOM: true }).decode(new Uint8Array([0xef, 0xbb, 0xbf, 0x68])).length);
console.log(JSON.stringify(decoder.decode(new Uint8Array([0x61, 0xff, 0xc3, 0x62, 0xe2, 0x82]))));
console.log(decoder.decode(new Uint8Array([104, 105]).buffer), decoder.decode(new Uint16Array([0x6968])), decoder.decode(new Uint8Array([0, 104, 105, 0]).subarray(1, 3)));
console.log(new TextDecoder('utf-16le').decode(new Uint8Array([0xff, 0xfe, 0x68, 0, 0x3d, 0xd8, 0x00, 0xde])), JSON.stringify(new TextDecoder('utf-16le').decode(new Uint8Array([0x68, 0, 0x69]))));
console.log(new TextDecoder('latin1').decode(new Uint8Array([0x63, 0x61, 0x66, 0xe9, 0x80, 0x99])), new TextDecoder('ascii').encoding, new TextDecoder(' UTF8 ').encoding);
console.log(new TextDecoder('utf8', { fatal: true }), new TextDecoder('unicode-1-1-utf-8').encoding);

// === Errors ===
for (const make of [
  () => TextEncoder(),
  () => TextDecoder(),
  () => new TextDecoder('nope'),
  () => new TextDecoder('utf-8', { fatal: true }).decode(new Uint8Array([0xff])),
  () => new TextDecoder('utf-16le', { fatal: true }).decode(new Uint8Array([1])),
  () => new TextDecoder().decode('x'),
  () => new TextDecoder().decode([1, 2]),
  () => new TextEncoder().encodeInto('a', []),
  () => new TextEncoder().encodeInto('a', new Uint16Array(2)),
  () => new TextEncoder().encodeInto('a', 5),
]) {
  try {
    console.log(make());
  } catch (err) {
    console.log(err.constructor.name, err.message);
  }
}
