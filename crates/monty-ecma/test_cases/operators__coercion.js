// === Arithmetic ===
console.log(7 / 2, 7 % 3, -7 % 3, 2 ** 10, 2 ** -1, 1 / 0, -1 / 0, 0 / 0);
console.log(0.1 + 0.2, 1e300 * 1e10, 5 - '2', '5' * '2', '5' + 2, 5 + '2', '3' - - '1');
console.log(1 + null, 1 + undefined, 1 + true, 'a' + null, [] + [], [] + {}, [1, 2] + [3]);
console.log(+'', +' 12 ', +'0x1f', +'1e3', +'abc', +[], +[5], +[1, 2], +null, +undefined, +true);

// === Bitwise and shifts ===
console.log(5 & 3, 5 | 3, 5 ^ 3, ~5, 1 << 31, 1 << 32, -1 >> 1, -1 >>> 0, -1 >>> 28, 2 ** 32 | 0);
console.log(1.9 | 0, -1.9 | 0, NaN | 0, Infinity | 0, '12' | 0);

// === Increment and decrement ===
let n = 1;
console.log(n++, n, ++n, n--, n, --n);
const obj = { p: 5 };
console.log(obj.p++, obj.p, --obj.p, obj['p']++, obj.p);
let s = '5';
console.log(s++, s, typeof s);

// === Compound assignment ===
let x = 10;
x += 5;
x -= 3;
x *= 2;
x /= 4;
x %= 4;
x **= 3;
x <<= 1;
x |= 1;
console.log(x);
let str = 'a';
str += 1;
str += null;
console.log(str);
let u;
u ??= 'set';
u ||= 'ignored';
u &&= 'and';
console.log(u);
const o = { count: 0 };
o.count += 1;
o.count ||= 99;
o.missing ??= 'filled';
console.log(o);

// === Equality ===
console.log(1 == '1', 1 === '1', null == undefined, null === undefined, NaN == NaN, NaN === NaN);
console.log(0 == '', 0 == '0', '' == '0', false == 'false', false == '0', [] == false, [1] == 1);
console.log(null == 0, null >= 0, undefined == 0, {} == {}, '1,2' == [1, 2], 'a' == new String('a'));
console.log(0 === -0, Object.is(0, -0), Object.is(NaN, NaN));

// === Relational ===
console.log(2 < 12, '2' < '12', '2' < 12, 'a' < 'b', 'B' < 'a', null < 1, undefined < 1, NaN < 1);
console.log([2] > 1, 'abc' <= 'abd', '' < 'a', 1 <= '1', 1 >= '1');

// === typeof, void, delete, in, instanceof ===
console.log(typeof 1, typeof 'a', typeof true, typeof undefined, typeof null, typeof {}, typeof [], typeof (() => {}));
console.log(typeof Symbol(), typeof notDeclared, void 0, void 'x');
const d = { a: 1, b: 2 };
console.log(delete d.a, d, 'b' in d, 'a' in d, 0 in [1], 'length' in [], delete d.nope);
console.log([] instanceof Array, [] instanceof Object, {} instanceof Array, (() => {}) instanceof Function);

// === Truthiness ===
console.log(!!'', !!'0', !!0, !!-0, !!NaN, !!null, !!undefined, !![], !!{}, !!'false');
console.log(1 && 2, 0 && 2, 1 || 2, 0 || 2, null ?? 0, 0 ?? 1, !0 + !0);

// === Conditional and precedence ===
console.log(1 + 2 * 3 ** 2, (1 + 2) * 3, -(2 ** 2), 2 * -3, 10 - 2 - 3, 2 ** 3 ** 2, 1 < 2 < 3, 3 > 2 > 1);
console.log(true ? 'yes' : 'no', 0 ? 'yes' : null ? 'inner' : 'outer');

// === String conversion ===
console.log(String(123), String(null), String(undefined), String(true), String([1, [2, 3]]), String({}));
console.log(`${1}${'2'}${null}${undefined}${[3, 4]}${{}}`, '' + 1.0, '' + 1.5e300, '' + -0, '' + 2e-7);
console.log(Number('  42  '), Number(''), Number('1_000'), Number('0b101'), Number('0o17'), Number('-0x10'));
console.log(parseInt('42px'), parseInt('  0x1A'), parseInt('101', 2), parseInt('z', 36), parseInt(''), parseFloat('3.14abc'));
console.log(parseInt('08'), parseFloat('.5'), parseFloat('-.5e1'), parseFloat('Infinityx'), isNaN('abc'), isFinite('12'));

// === templates with more than 255 pieces ===
const holes = Array.from({ length: 300 }, (_, i) => i);
const wide = `<td>${holes[0]}</td>
<td>${holes[1]}</td>
<td>${holes[2]}</td>
<td>${holes[3]}</td>
<td>${holes[4]}</td>
<td>${holes[5]}</td>
<td>${holes[6]}</td>
<td>${holes[7]}</td>
<td>${holes[8]}</td>
<td>${holes[9]}</td>
<td>${holes[10]}</td>
<td>${holes[11]}</td>
<td>${holes[12]}</td>
<td>${holes[13]}</td>
<td>${holes[14]}</td>
<td>${holes[15]}</td>
<td>${holes[16]}</td>
<td>${holes[17]}</td>
<td>${holes[18]}</td>
<td>${holes[19]}</td>
<td>${holes[20]}</td>
<td>${holes[21]}</td>
<td>${holes[22]}</td>
<td>${holes[23]}</td>
<td>${holes[24]}</td>
<td>${holes[25]}</td>
<td>${holes[26]}</td>
<td>${holes[27]}</td>
<td>${holes[28]}</td>
<td>${holes[29]}</td>
<td>${holes[30]}</td>
<td>${holes[31]}</td>
<td>${holes[32]}</td>
<td>${holes[33]}</td>
<td>${holes[34]}</td>
<td>${holes[35]}</td>
<td>${holes[36]}</td>
<td>${holes[37]}</td>
<td>${holes[38]}</td>
<td>${holes[39]}</td>
<td>${holes[40]}</td>
<td>${holes[41]}</td>
<td>${holes[42]}</td>
<td>${holes[43]}</td>
<td>${holes[44]}</td>
<td>${holes[45]}</td>
<td>${holes[46]}</td>
<td>${holes[47]}</td>
<td>${holes[48]}</td>
<td>${holes[49]}</td>
<td>${holes[50]}</td>
<td>${holes[51]}</td>
<td>${holes[52]}</td>
<td>${holes[53]}</td>
<td>${holes[54]}</td>
<td>${holes[55]}</td>
<td>${holes[56]}</td>
<td>${holes[57]}</td>
<td>${holes[58]}</td>
<td>${holes[59]}</td>
<td>${holes[60]}</td>
<td>${holes[61]}</td>
<td>${holes[62]}</td>
<td>${holes[63]}</td>
<td>${holes[64]}</td>
<td>${holes[65]}</td>
<td>${holes[66]}</td>
<td>${holes[67]}</td>
<td>${holes[68]}</td>
<td>${holes[69]}</td>
<td>${holes[70]}</td>
<td>${holes[71]}</td>
<td>${holes[72]}</td>
<td>${holes[73]}</td>
<td>${holes[74]}</td>
<td>${holes[75]}</td>
<td>${holes[76]}</td>
<td>${holes[77]}</td>
<td>${holes[78]}</td>
<td>${holes[79]}</td>
<td>${holes[80]}</td>
<td>${holes[81]}</td>
<td>${holes[82]}</td>
<td>${holes[83]}</td>
<td>${holes[84]}</td>
<td>${holes[85]}</td>
<td>${holes[86]}</td>
<td>${holes[87]}</td>
<td>${holes[88]}</td>
<td>${holes[89]}</td>
<td>${holes[90]}</td>
<td>${holes[91]}</td>
<td>${holes[92]}</td>
<td>${holes[93]}</td>
<td>${holes[94]}</td>
<td>${holes[95]}</td>
<td>${holes[96]}</td>
<td>${holes[97]}</td>
<td>${holes[98]}</td>
<td>${holes[99]}</td>
<td>${holes[100]}</td>
<td>${holes[101]}</td>
<td>${holes[102]}</td>
<td>${holes[103]}</td>
<td>${holes[104]}</td>
<td>${holes[105]}</td>
<td>${holes[106]}</td>
<td>${holes[107]}</td>
<td>${holes[108]}</td>
<td>${holes[109]}</td>
<td>${holes[110]}</td>
<td>${holes[111]}</td>
<td>${holes[112]}</td>
<td>${holes[113]}</td>
<td>${holes[114]}</td>
<td>${holes[115]}</td>
<td>${holes[116]}</td>
<td>${holes[117]}</td>
<td>${holes[118]}</td>
<td>${holes[119]}</td>
<td>${holes[120]}</td>
<td>${holes[121]}</td>
<td>${holes[122]}</td>
<td>${holes[123]}</td>
<td>${holes[124]}</td>
<td>${holes[125]}</td>
<td>${holes[126]}</td>
<td>${holes[127]}</td>
<td>${holes[128]}</td>
<td>${holes[129]}</td>
<td>${holes[130]}</td>
<td>${holes[131]}</td>
<td>${holes[132]}</td>
<td>${holes[133]}</td>
<td>${holes[134]}</td>
<td>${holes[135]}</td>
<td>${holes[136]}</td>
<td>${holes[137]}</td>
<td>${holes[138]}</td>
<td>${holes[139]}</td>
<td>${holes[140]}</td>
<td>${holes[141]}</td>
<td>${holes[142]}</td>
<td>${holes[143]}</td>
<td>${holes[144]}</td>
<td>${holes[145]}</td>
<td>${holes[146]}</td>
<td>${holes[147]}</td>
<td>${holes[148]}</td>
<td>${holes[149]}</td>
<td>${holes[150]}</td>
<td>${holes[151]}</td>
<td>${holes[152]}</td>
<td>${holes[153]}</td>
<td>${holes[154]}</td>
<td>${holes[155]}</td>
<td>${holes[156]}</td>
<td>${holes[157]}</td>
<td>${holes[158]}</td>
<td>${holes[159]}</td>
<td>${holes[160]}</td>
<td>${holes[161]}</td>
<td>${holes[162]}</td>
<td>${holes[163]}</td>
<td>${holes[164]}</td>
<td>${holes[165]}</td>
<td>${holes[166]}</td>
<td>${holes[167]}</td>
<td>${holes[168]}</td>
<td>${holes[169]}</td>
<td>${holes[170]}</td>
<td>${holes[171]}</td>
<td>${holes[172]}</td>
<td>${holes[173]}</td>
<td>${holes[174]}</td>
<td>${holes[175]}</td>
<td>${holes[176]}</td>
<td>${holes[177]}</td>
<td>${holes[178]}</td>
<td>${holes[179]}</td>
<td>${holes[180]}</td>
<td>${holes[181]}</td>
<td>${holes[182]}</td>
<td>${holes[183]}</td>
<td>${holes[184]}</td>
<td>${holes[185]}</td>
<td>${holes[186]}</td>
<td>${holes[187]}</td>
<td>${holes[188]}</td>
<td>${holes[189]}</td>
<td>${holes[190]}</td>
<td>${holes[191]}</td>
<td>${holes[192]}</td>
<td>${holes[193]}</td>
<td>${holes[194]}</td>
<td>${holes[195]}</td>
<td>${holes[196]}</td>
<td>${holes[197]}</td>
<td>${holes[198]}</td>
<td>${holes[199]}</td>
<td>${holes[200]}</td>
<td>${holes[201]}</td>
<td>${holes[202]}</td>
<td>${holes[203]}</td>
<td>${holes[204]}</td>
<td>${holes[205]}</td>
<td>${holes[206]}</td>
<td>${holes[207]}</td>
<td>${holes[208]}</td>
<td>${holes[209]}</td>
<td>${holes[210]}</td>
<td>${holes[211]}</td>
<td>${holes[212]}</td>
<td>${holes[213]}</td>
<td>${holes[214]}</td>
<td>${holes[215]}</td>
<td>${holes[216]}</td>
<td>${holes[217]}</td>
<td>${holes[218]}</td>
<td>${holes[219]}</td>
<td>${holes[220]}</td>
<td>${holes[221]}</td>
<td>${holes[222]}</td>
<td>${holes[223]}</td>
<td>${holes[224]}</td>
<td>${holes[225]}</td>
<td>${holes[226]}</td>
<td>${holes[227]}</td>
<td>${holes[228]}</td>
<td>${holes[229]}</td>
<td>${holes[230]}</td>
<td>${holes[231]}</td>
<td>${holes[232]}</td>
<td>${holes[233]}</td>
<td>${holes[234]}</td>
<td>${holes[235]}</td>
<td>${holes[236]}</td>
<td>${holes[237]}</td>
<td>${holes[238]}</td>
<td>${holes[239]}</td>
<td>${holes[240]}</td>
<td>${holes[241]}</td>
<td>${holes[242]}</td>
<td>${holes[243]}</td>
<td>${holes[244]}</td>
<td>${holes[245]}</td>
<td>${holes[246]}</td>
<td>${holes[247]}</td>
<td>${holes[248]}</td>
<td>${holes[249]}</td>
<td>${holes[250]}</td>
<td>${holes[251]}</td>
<td>${holes[252]}</td>
<td>${holes[253]}</td>
<td>${holes[254]}</td>
<td>${holes[255]}</td>
<td>${holes[256]}</td>
<td>${holes[257]}</td>
<td>${holes[258]}</td>
<td>${holes[259]}</td>
<td>${holes[260]}</td>
<td>${holes[261]}</td>
<td>${holes[262]}</td>
<td>${holes[263]}</td>
<td>${holes[264]}</td>
<td>${holes[265]}</td>
<td>${holes[266]}</td>
<td>${holes[267]}</td>
<td>${holes[268]}</td>
<td>${holes[269]}</td>
<td>${holes[270]}</td>
<td>${holes[271]}</td>
<td>${holes[272]}</td>
<td>${holes[273]}</td>
<td>${holes[274]}</td>
<td>${holes[275]}</td>
<td>${holes[276]}</td>
<td>${holes[277]}</td>
<td>${holes[278]}</td>
<td>${holes[279]}</td>
<td>${holes[280]}</td>
<td>${holes[281]}</td>
<td>${holes[282]}</td>
<td>${holes[283]}</td>
<td>${holes[284]}</td>
<td>${holes[285]}</td>
<td>${holes[286]}</td>
<td>${holes[287]}</td>
<td>${holes[288]}</td>
<td>${holes[289]}</td>
<td>${holes[290]}</td>
<td>${holes[291]}</td>
<td>${holes[292]}</td>
<td>${holes[293]}</td>
<td>${holes[294]}</td>
<td>${holes[295]}</td>
<td>${holes[296]}</td>
<td>${holes[297]}</td>
<td>${holes[298]}</td>
<td>${holes[299]}</td>
`;
console.log(wide.length, wide.slice(0, 12), wide.slice(-12));

// === logical assignment on computed keys yields the value ===
const groups = {};
for (const [k, v] of [['a', 1], ['b', 2], ['a', 3]]) (groups[k] ||= []).push(v);
const defaults = { a: 1 };
console.log(groups, (defaults['z'] ??= 5), (defaults['a'] ??= 6));

// === optional calls, parenthesized callees and delete ===
const callee = { v: 1, f() { return this.v } };
console.log(callee.g?.(), callee.f?.(), callee['g']?.(), callee['f']?.(), callee.n?.m?.(), (callee.f)());
const deletable = { b: 1, c: 2 };
const missing = null;
console.log(delete deletable?.b, delete (deletable.c), delete missing?.x, deletable);
