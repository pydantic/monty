import urllib.parse
from urllib import parse
from urllib.parse import quote, urlparse, urlsplit

assert urllib.parse is parse
assert urllib.parse.quote is quote

# === URL components and result methods ===
url = 'https://user:pass@EXAMPLE.com:8443/a;p?q=1#frag'
result = urlparse(url)
assert isinstance(result, parse.ParseResult)
assert result == ('https', 'user:pass@EXAMPLE.com:8443', '/a', 'p', 'q=1', 'frag')
scheme, netloc, path, params, query, fragment = result
assert (scheme, path, params, query, fragment) == ('https', '/a', 'p', 'q=1', 'frag')
assert result[:2] == (scheme, netloc)
assert result.index(path) == 2
assert result.count(params) == 1
assert query in result
assert repr(result) == (
    "ParseResult(scheme='https', netloc='user:pass@EXAMPLE.com:8443', path='/a', params='p', query='q=1', fragment='frag')"
)
assert (result.username, result.password, result.hostname, result.port) == ('user', 'pass', 'example.com', 8443)
assert result.geturl() == url
assert result._asdict()['params'] == 'p'
assert result._replace(fragment='').geturl() == 'https://user:pass@EXAMPLE.com:8443/a;p?q=1'
assert parse.ParseResult._make(tuple(result)) == result

split = urlsplit(url)
assert split.path == '/a;p'
assert split.geturl() == url
assert urlsplit('//example.com/path', scheme='https').scheme == 'https'
assert urlsplit('https://example.com/a#b', allow_fragments=False).path == '/a#b'
assert urlsplit(' \r\nhttps://exa\tmple.com/a').hostname == 'example.com'
assert parse.urlunsplit(('https', 'example.com', 'a', 'b=1', '')) == 'https://example.com/a?b=1'
assert parse.urlunparse(('http', 'example.com', '/a', 'p', '', '')) == 'http://example.com/a;p'

raw = urlsplit(b'https://User@EXAMPLE.COM:42/a')
assert isinstance(raw, parse.SplitResultBytes)
assert (raw.username, raw.password, raw.hostname, raw.port) == (b'User', None, b'example.com', 42)
assert raw.geturl() == b'https://User@EXAMPLE.COM:42/a'
assert raw.decode().encode() == raw
assert urlparse(b'/a;p').decode().geturl() == '/a;p'
assert parse.urldefrag('https://example.com/a?q=1#frag').url == 'https://example.com/a?q=1'
assert parse.urldefrag(b'/a#frag').decode().fragment == 'frag'
assert parse.urldefrag(b'/a#frag').geturl() == b'/a#frag'

match raw:
    case parse.SplitResultBytes(scheme, _, path, _, _):
        assert (scheme, path) == (b'https', b'/a')
    case _:
        assert False, 'expected a positional SplitResultBytes match'

# === Cached URL components ===
cached_url = 'https://example.com/original'
try:
    urlsplit(cached_url)._values = ('https', 'example.com', '/changed', '', '')
except AttributeError:
    pass
assert urlsplit(cached_url).path == '/original'

# === Joining ===
assert parse.urljoin('file', 'other') == 'other'
assert parse.urljoin('https://example.com/dir/file', '../a//b') == 'https://example.com/a/b'
assert parse.urljoin('https://example.com/dir/file', '//other.example/path') == 'https://other.example/path'
assert parse.urljoin(b'https://example.com/dir/file?q=1', b'#frag') == b'https://example.com/dir/file?q=1#frag'

# === Bracketed hosts and netloc validation ===
assert urlsplit('http://[fe80::ABCD%MyZone]:80/').hostname == 'fe80::abcd%MyZone'
assert urlsplit('http://[::ffff:192.0.2.1]/').hostname == '::ffff:192.0.2.1'
assert urlsplit('http://[1:2:3:4:5:6:7:8]/').hostname == '1:2:3:4:5:6:7:8'
assert urlsplit('http://[v1.example]/').hostname == 'v1.example'
for bad_url, message in [
    ('http://[::1/', 'Invalid IPv6 URL'),
    ('http://[::1]suffix/', 'Invalid IPv6 URL'),
    ('http://[192.0.2.1]/', 'An IPv4 address cannot be in brackets'),
    ('http://[1::2::3]/', "'1::2::3' does not appear to be an IPv4 or IPv6 address"),
    ('http://[::ffff:192.00.2.1]/', "'::ffff:192.00.2.1' does not appear to be an IPv4 or IPv6 address"),
    ('http://[fe80::1%]/', "'fe80::1%' does not appear to be an IPv4 or IPv6 address"),
    ('http://[vX.example]/', 'IPvFuture address is invalid'),
    ('http://exa／mple/', "netloc 'exa／mple' contains invalid characters under NFKC normalization"),
]:
    try:
        urlsplit(bad_url)
        assert False, 'expected an invalid netloc to raise ValueError'
    except ValueError as exc:
        assert str(exc) == message

try:
    urlsplit('https://example.com:65536').port
    assert False, 'expected an out-of-range port to raise ValueError'
except ValueError as exc:
    assert str(exc) == 'Port out of range 0-65535'

# === Quoting and escaping ===
assert quote('café/ +') == 'caf%C3%A9/%20%2B'
assert quote('你好', safe='你') == '%E4%BD%A0%E5%A5%BD'
assert parse.quote_plus(b'a/ +') == 'a%2F+%2B'
assert parse.quote_from_bytes(b'/\x00\xff', safe=b'/') == '/%00%FF'
assert parse.quote_from_bytes(b'abc/~') == 'abc/~'
assert parse.quote_from_bytes(b'\xff' * 200_000) == '%FF' * 200_000
assert parse.unquote('a%20caf%C3%A9%ZZ') == 'a café%ZZ'
assert parse.unquote('日本語%20%FF') == '日本語 �'
assert parse.unquote(b'') == ''
assert parse.unquote_plus('a+%2B') == 'a +'
assert parse.unquote_to_bytes('é%00%ff%') == b'\xc3\xa9\x00\xff%'
assert parse.unquote_to_bytes('') == b''

# === Query strings ===
assert parse.parse_qs('x=1&x=2&name=a+b&empty=', keep_blank_values=True) == {
    'x': ['1', '2'],
    'name': ['a b'],
    'empty': [''],
}
assert parse.parse_qsl(b'x=%ff;y=a+b', separator=';') == [(b'x', b'\xff'), (b'y', b'a b')]
assert parse.parse_qsl('x=1;y=2', separator=b';') == [('x', '1'), ('y', '2')]
assert parse.parse_qsl(None) == []
assert parse.urlencode({'x': ['a b', 'c/d'], 'y': 3}, doseq=True) == 'x=a+b&x=c%2Fd&y=3'
assert parse.urlencode([('z', b'/'), ('z', 'a b')], quote_via=quote) == 'z=%2F&z=a%20b'

for query, options, message in [
    ('x=1&y=2', {'max_num_fields': 1}, 'Max number of fields exceeded'),
    ('x=1&bad', {'strict_parsing': True}, "bad query field: 'bad'"),
    ('x=1', {'separator': ''}, 'Separator must be of type string or bytes.'),
]:
    try:
        parse.parse_qsl(query, **options)
        assert False, 'expected parse_qsl() to raise ValueError'
    except ValueError as exc:
        assert str(exc) == message

parse.clear_cache()
assert urlsplit(url) == split
