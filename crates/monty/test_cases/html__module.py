import html
import html.entities
from html.parser import HTMLParser

# === escape ===
assert (
    html.escape('<a href="x">Tom & \'Jerry\'</a>')
    == '&lt;a href=&quot;x&quot;&gt;Tom &amp; &#x27;Jerry&#x27;&lt;/a&gt;'
)
assert html.escape('<a href="x">\'</a>', quote=False) == '&lt;a href="x"&gt;\'&lt;/a&gt;'
assert html.escape('&amp;') == '&amp;amp;'
assert html.escape('') == ''
assert html.escape('plain text é') == 'plain text é'

# === unescape: named references ===
assert html.unescape('no references') == 'no references'
assert html.unescape('&amp; &lt; &gt; &quot; &apos;') == '& < > " \''
assert html.unescape('&AMP;&amp') == '&&'
assert html.unescape('&Amp;') == '&Amp;'
assert html.unescape('&eacute;t&eacute;') == 'été'
assert html.unescape('&notin; &notit; &notin') == '∉ ¬it; ¬in'
assert html.unescape('&acE;') == '∾̳'
assert html.unescape('&CounterClockwiseContourIntegral;') == '∳'
assert html.unescape('&svadilfari;') == '&svadilfari;'

# === unescape: numeric and hex references ===
assert html.unescape('&#65;&#97&#x41;&#X61;&#x2603;') == 'AaAa☃'
assert html.unescape('&#0000065;') == 'A'
assert html.unescape('&#x1F600;') == '\U0001f600'
assert html.unescape('&#34;;&#x22;quot;') == '";"quot;'

# === unescape: invalid and edge references ===
assert html.unescape('&#0;') == '�'
assert html.unescape('&#xD800;&#1114112;&#1000000000000;') == '���'
assert html.unescape('&#x80;&#x95;&#x9d;&#13;') == '€•\x9d\r'
assert html.unescape('&#1;&#xb;&#xfffe;&#x10ffff;') == ''
assert html.unescape('& &# &#x &#y; &0 &;') == '& &# &#x &#y; &0 &;'
assert html.unescape('&amp;' * 3) == '&&&'
assert html.unescape('&#123; ' * 50) == '{ ' * 50

# === entities tables ===
assert html.entities.name2codepoint['amp'] == 38
assert html.entities.name2codepoint['eacute'] == 0xE9
assert html.entities.codepoint2name[60] == 'lt'
assert html.entities.entitydefs['nbsp'] == '\xa0'
assert html.entities.html5['amp;'] == '&'
assert html.entities.html5['amp'] == '&'
assert html.entities.html5['NotNestedGreaterGreater;'] == '⪢̸'
assert len(html.entities.name2codepoint) == 252
assert len(html.entities.codepoint2name) == 252
assert len(html.entities.html5) == 2231
assert html.entities.__all__ == ['html5', 'name2codepoint', 'codepoint2name', 'entitydefs']


# === HTMLParser subclass ===
class Collector(HTMLParser):
    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        self.events = []

    def handle_starttag(self, tag, attrs):
        self.events.append(('start', tag, attrs))

    def handle_endtag(self, tag):
        self.events.append(('end', tag))

    def handle_startendtag(self, tag, attrs):
        self.events.append(('startend', tag, attrs))

    def handle_data(self, data):
        self.events.append(('data', data))

    def handle_comment(self, data):
        self.events.append(('comment', data))

    def handle_decl(self, decl):
        self.events.append(('decl', decl))

    def handle_pi(self, data):
        self.events.append(('pi', data))

    def handle_entityref(self, name):
        self.events.append(('entityref', name))

    def handle_charref(self, name):
        self.events.append(('charref', name))


parser = Collector()
parser.feed(
    '<!DOCTYPE html><html><head><title>T &amp; t</title></head>'
    '<body class="a b" id=x checked data-v=\'&lt;q&gt;\'><p>Hi<br/>there<!-- note --><?pi x?></p>'
    '<script>if (a<b) {}</script></body></html>'
)
parser.close()
assert parser.events == [
    ('decl', 'DOCTYPE html'),
    ('start', 'html', []),
    ('start', 'head', []),
    ('start', 'title', []),
    ('data', 'T & t'),
    ('end', 'title'),
    ('end', 'head'),
    ('start', 'body', [('class', 'a b'), ('id', 'x'), ('checked', None), ('data-v', '<q>')]),
    ('start', 'p', []),
    ('data', 'Hi'),
    ('startend', 'br', []),
    ('data', 'there'),
    ('comment', ' note '),
    ('pi', 'pi x?'),
    ('end', 'p'),
    ('start', 'script', []),
    ('data', 'if (a<b) {}'),
    ('end', 'script'),
    ('end', 'body'),
    ('end', 'html'),
]

# === HTMLParser: references without convert_charrefs ===
parser = Collector(convert_charrefs=False)
parser.feed('<P>A &amp; B &#65; &#x42;</P>')
parser.close()
assert parser.events == [
    ('start', 'p', []),
    ('data', 'A '),
    ('entityref', 'amp'),
    ('data', ' B '),
    ('charref', '65'),
    ('data', ' '),
    ('charref', 'x42'),
    ('end', 'p'),
]

# === HTMLParser: input fed in pieces ===
parser = Collector()
for piece in ['<a hr', 'ef="/x">li', 'nk</', 'a> &am', 'p; done']:
    parser.feed(piece)
parser.close()
assert parser.events == [
    ('start', 'a', [('href', '/x')]),
    ('data', 'li'),
    ('data', 'nk'),
    ('end', 'a'),
    ('data', ' & done'),
]
assert parser.getpos() == (1, 32)

# === HTMLParser: get_starttag_text and reset ===
parser = Collector()
parser.feed('<IMG SRC="a.png" Alt=x>')
assert parser.get_starttag_text() == '<IMG SRC="a.png" Alt=x>'
assert parser.events == [('start', 'img', [('src', 'a.png'), ('alt', 'x')])]
parser.reset()
parser.feed('<b>')
assert parser.get_starttag_text() == '<b>'
