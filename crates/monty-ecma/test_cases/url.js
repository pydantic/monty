// === URL parsing and components ===
const u = new URL('https://user:pa ss@Example.COM:8080/a/../b/c%20d?x=1&y=two+words#frag');
console.log(u.href);
console.log(u.origin, u.protocol, u.username, u.password, u.host, u.hostname, u.port);
console.log(u.pathname, u.search, u.hash);
console.log(String(u), JSON.stringify({ u }), u.toString() === u.href);
console.log(Object.prototype.toString.call(u), u instanceof URL);

// relative resolution against a base
console.log(new URL('../x?q', 'https://a.example/p/q/r').href);
console.log(new URL('//cdn.example/lib.js', 'https://a.example').href);
console.log(new URL('/api', new URL('https://a.example/deep/path')).href);
console.log(new URL('http://example.com:80/').port, new URL('https://example.com:443/').host);
console.log(new URL('file:///tmp/x.txt').pathname, new URL('file:///tmp/x.txt').origin);
console.log(new URL('mailto:ada@example.com').pathname, new URL('data:text/plain,hi').protocol);
console.log(new URL('https://münchen.de/').hostname, new URL('http://[::1]:3000/').host);

// invalid input
for (const [input, base] of [['not a url'], ['/relative'], ['http://'], ['x', 'nope']]) {
  try {
    new URL(input, base);
    console.log('parsed', input);
  } catch (err) {
    console.log(err.name, err.message);
  }
}
console.log(URL.canParse('https://ok.example'), URL.canParse('nope'), URL.canParse('/p', 'https://b.example'));
console.log(URL.parse('nope'), URL.parse('/p', 'https://b.example').href);

// === setters ===
const s = new URL('https://example.com/start');
s.pathname = '/new path';
s.search = 'a=1&b=2';
s.hash = 'top';
s.port = '8443';
s.hostname = 'other.example';
console.log(s.href);
s.port = 'not a port';
s.protocol = 'ftp';
console.log(s.href);
s.protocol = 'http';
s.port = '80';
console.log(s.href, s.port);
s.username = 'me';
s.password = 'secret';
console.log(s.href);
s.search = '';
s.hash = '';
console.log(s.href);
s.href = 'https://reset.example/?k=v';
console.log(s.href, s.searchParams.get('k'));
try {
  s.href = 'bad';
} catch (err) {
  console.log(err.name, err.message, s.href);
}

// === URLSearchParams ===
const p = new URLSearchParams('?a=1&b=2&a=3&space=x+y&enc=%26%3D');
console.log(p.get('a'), p.getAll('a'), p.get('missing'), p.has('b'), p.has('a', '3'), p.has('a', '9'));
console.log(p.get('space'), p.get('enc'), p.size);
p.append('c', 'hello world');
p.set('a', 'only');
p.delete('b');
console.log(p.toString(), p.size);
p.append('z', '1');
p.append('d', '2');
p.sort();
console.log(p.toString());
p.delete('z', 'nope');
p.delete('d', '2');
console.log(p.toString());
console.log([...p], [...p.keys()], [...p.values()], [...p.entries()].length);
const seen = [];
p.forEach((value, key, params) => seen.push(key + '=' + value + ':' + (params === p)));
console.log(seen.join(' '));
console.log(new URLSearchParams({ q: 'search term', n: 5, flag: true }).toString());
console.log(new URLSearchParams([['x', '1'], ['y', '2']]).toString());
console.log(new URLSearchParams(new Map([['m', 'v']])).toString());
console.log(new URLSearchParams(p).toString() === p.toString());
console.log(new URLSearchParams('').toString(), new URLSearchParams().size, String(new URLSearchParams('a=b=c')));
console.log(new URLSearchParams('é=ü&emoji=😀').toString(), new URLSearchParams('%zz=%').get('%zz'));
console.log(Object.prototype.toString.call(p));
try {
  new URLSearchParams([['only-one']]);
} catch (err) {
  console.log(err.name, err.message);
}
try {
  p.get();
} catch (err) {
  console.log(err.name, err.message);
}
try {
  p.append('x');
} catch (err) {
  console.log(err.name, err.message);
}

// === a URL and its searchParams stay in sync ===
const api = new URL('https://api.example/items?page=1');
console.log(api.searchParams === api.searchParams);
api.searchParams.set('page', '2');
api.searchParams.append('tag', 'a b');
console.log(api.href, api.search);
api.search = '?fresh=yes';
console.log(api.searchParams.get('fresh'), api.searchParams.get('page'));
api.searchParams.delete('fresh');
console.log(api.href);
const built = new URL('https://example.com/search');
for (const [k, v] of Object.entries({ q: 'monty js', lang: 'en' })) built.searchParams.set(k, v);
console.log(built.toString());

// === console.log ===
console.log(new URL('https://example.com/p?q=1#h'));
console.log(new URLSearchParams('a=1&b=2'));
console.log(new URLSearchParams());

// === URI functions ===
console.log(encodeURIComponent('a b&c=d/e?f#g;h,i+j$k@l:m'), encodeURI('https://x.example/a b?q=1&r=ü#f'));
console.log(encodeURIComponent("-_.!~*'()"), encodeURIComponent('é😀'), encodeURIComponent(42));
console.log(decodeURIComponent('a%20b%26c%3D%C3%A9%F0%9F%98%80'), decodeURI('%3Fa%20b%23'), decodeURI('%41%2F'));
for (const [fn, input] of [[encodeURIComponent, '\uD800'], [decodeURIComponent, '%'], [decodeURIComponent, '%E0%A4%A'], [decodeURIComponent, '%C0%80'], [decodeURI, '%FF']]) {
  try {
    console.log(fn(input));
  } catch (err) {
    console.log(fn.name, err.name, err.message);
  }
}
