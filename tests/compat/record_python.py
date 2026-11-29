"""Records what Python does, for the Rust unit tests to match: .venv/bin/python tests/compat/record_python.py

Writes tests/fixtures/python/{lookup,claude_request,store}.json. Run it only when server.py's behavior changes.
"""
import csv
import gzip
import io
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / 'tests/fixtures/python'
sys.path.insert(0, str(ROOT))
os.environ['READER_DATA'] = tempfile.mkdtemp()
import jiter  # noqa: E402
import server  # noqa: E402
from tests.api.fakes import FakeServices, claude_answer  # noqa: E402
from tests.api.support import Client, ServerProcess  # noqa: E402

ANSWER = {'detected_language': 'en', 'translation_lines': ['Это "было" \\ лучшее', '', 'и é😀\n'],
          'sentence_translation': '', 'explanation': 'x ',
          'dictionary': {'lemma': 'be', 'part_of_speech': '', 'other_senses': ['a', 'b']}}
# headers that only describe the SDK or this computer
SKIPPED = ('host', 'accept-encoding', 'connection', 'user-agent', 'content-length', 'authorization')


def save(name, value):
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / f'{name}.json').write_text(json.dumps(value, ensure_ascii=False, indent=1) + '\n')


def partial(text):
    try:
        return {'value': jiter.from_json(text, partial_mode='trailing-strings')}
    except ValueError:
        return None


def lookup():
    texts = ['', '  a  b ', 'a\r\nb', 'a\rb', 'a\n\n\n\nb', '\n\n a \n\n', 'a\t\x0b\x0c\x1c\x85\xa0 　b', ' \n \n \n x',
             'a b​c', 'яя яя', 'x ' * 5, 'a \n b', ' a\n\x1f']
    lines = [['one'], ['one', '', 'three'], ['a', 'b']]
    answers = [
        {}, {'translation_lines': []}, {'translation_lines': ['eins']}, {'translation_lines': ['eins', 'x', 'drei']},
        {'translation_lines': ['a', 'b', 'c', 'd']}, {'translation_lines': None, 'dictionary': None},
        {'translation_lines': ['x'], 'sentence_translation': 's', 'explanation': 'e', 'detected_language': ' iw '},
        {'detected_language': 'zh', 'dictionary': {'lemma': 'run'}}, {'detected_language': 'jw', 'dictionary': {}},
        {'detected_language': ' ', 'dictionary': {'part_of_speech': 'verb', 'other_senses': ['a', 'b', 'c', 'd']}},
        {'dictionary': {'lemma': 'run', 'part_of_speech': 'verb', 'other_senses': None}},
        {'dictionary': {'lemma': '', 'part_of_speech': '', 'other_senses': ['only']}},
    ]
    # ASCII escapes and raw characters, cut after every byte
    whole = [json.dumps(ANSWER, ensure_ascii=escaped).encode() for escaped in (False, True)]
    save('lookup', {
        'clean_text': [[text, limit, server.clean_text(text, limit)] for text in texts for limit in (3, 1001)],
        'is_short': [[text, server.is_short(text)] for text in [*texts, 'one two', 'one two three', 'a\nb\nc', 'a\x1cb\x85c']],
        'shape': [[answer, ls, 'fr', final, server.shape(answer, ls, 'fr', final=final)]
                  for answer in answers for ls in lines for final in (True, False)],
        'partial': [{'json': text.decode(), 'results': [partial(text[:i]) for i in range(len(text) + 1)]}
                    for text in whole],
    })


def claude_request():
    fakes = FakeServices()
    fakes.script('claude', claude_answer(ANSWER))
    running = ServerProcess(fakes.env, kind='python').start()
    try:
        client = Client(running.base)
        client.register('Reader')
        status, body, _ = client.req('POST', '/api/lookup', {
            'text': 'one\n\nthree “é”', 'target': 'ru', 'source': 'en', 'title': 'A Title', 'author': 'An "Author"'})
        assert status == 200, body
        sent = fakes.sent('claude')[0]
    finally:
        running.close()
        fakes.close()
    save('claude_request', {
        'method': sent.method, 'path': sent.path, 'query': sent.query, 'body': sent.json,
        'headers': {k: v for k, v in sorted(sent.headers.items()) if k not in SKIPPED and not k.startswith('x-stainless')}})


def with_reply(reply, call):
    """Run one of server.py's fetching functions on a given reply."""
    server._store_cache.clear()
    urls = []
    server.http_get = lambda url, timeout=20: urls.append(url) or io.BytesIO(json.dumps(reply).encode())
    return call(), urls[0]


def store():
    entry = '<entry><id>https://www.gutenberg.org/ebooks/{}.opds</id><title>{}</title>{}</entry>'
    feed = ('<?xml version="1.0" encoding="utf-8"?><feed xmlns="http://www.w3.org/2005/Atom" xmlns:o="urn:other">{}'
            '</feed>')
    feeds = [feed.format(body) for body in (
        '', '<link rel="next" href="x"/>', '<link rel="self" href="x"/><o:link rel="next"/><entry><link rel="next"/></entry>',
        entry.format(1, ' Faust (German) ', '<content> Goethe\n</content>') + entry.format(2, 'Odd (Klingon)', '')
        + entry.format('author/3', 'An author', '') + entry.format(4, 'Two (Latin) (French)', '<content/>')
        + entry.format(5, 'A &amp; B &#1078;(russian)', '<content type="text">X <b>bold</b> tail</content>')
        + entry.format(6, '(Dutch)', '<o:content>other</o:content>') + '<entry><title>No id</title></entry>'
        + entry.format(7, '<![CDATA[<i>CDATA</i> & more]]>', ''))]

    authors = ['Goethe, Johann Wolfgang von, 1749-1832; Taylor, Bayard [Translator]', 'Homer, BCE 750?-650?', 'Anonymous', '',
               'Somebody [Editor]', 'Caesar, Julius, BC 100-BC 44', 'X, ?-1500', 'Various; Other', 'Smith, J. (John), 1800-',
               '[Nobody]', 'Number 5, The', ' ;Second', 'Doe, Jane,  1900-2000 [Illustrator]', 'Толстой, Лев, 1828-1910']
    rows = [['Text#', 'Type', 'Issued', 'Title', 'Language', 'Authors', 'Subjects']]
    rows += [[str(100 - i), 'Text', '', f'Book  "{i}",\n part {i % 3}', ['en', 'de; en', '', ' ru ;'][i % 4], a, 's']
             for i, a in enumerate(authors)]
    rows += [['7', 'Sound', '', 'Book audio', 'en', ''], ['x', 'Text', '', 'Book', 'en', ''], ['', 'Text', '', 'Book', 'en', ''],
             ['8', 'Text'], ['9', 'Text', '', 'STRASSE und Straße', 'de', 'Я'], ['10', 'Text', '', 'part 1 first', 'en', ''],
             ['11', 'Text', '', 'я' * 301, 'ru', 'ж' * 301]]
    out = io.StringIO()
    csv.writer(out).writerows(rows)
    server.DATA.mkdir(exist_ok=True)
    server.CATALOG.write_bytes(gzip.compress(out.getvalue().encode()))
    searches = [['', '', 1], ['', 'de', 1], ['book', '', 1], ['PART 1', '', 1], ['part  1 book', 'en', 1], ['strasse', '', 1],
                ['STRAẞE', 'de', 1], ['толстой', '', 1], ['я', 'ru', 1], ['nothing', '', 1], ['', '', 2], ['goethe faust', '', 1]]

    names = ['Война и мир (Толстой)', 'Садко (А. К. Толстой; перевод)', 'Plain', 'Глава/1', 'RE:Homeros', 'ÄÖ:x', 'A:x', 'ЭСБЕ:x',
             'Two (a) (b)', 'Tail (a) x', '(only)', 'Nested ((a))', 'Space   ( b )', 'Empty ()']
    pages = [{'title': n, 'index': (i * 5) % 7} for i, n in enumerate(names)]
    pages += [{'title': 'No index'}, {'title': 'Disambiguation', 'index': 1, 'pageprops': {'disambiguation': ''}}]
    wikisource = [{'query': {'pages': pages}}, {'batchcomplete': True}, {'query': {}}]

    docs = [{'identifier': 'a_b.c-1', 'title': 'T', 'creator': ['A', 'B'], 'language': 'rus'},
            {'identifier': '../evil'}, {'identifier': '-x'}, {}, {'identifier': 'x' * 100}, {'identifier': 'x' * 101},
            {'identifier': 'n', 'title': [], 'creator': None, 'language': ['Klingon', 'German']},
            {'identifier': 'm', 'title': 5, 'creator': [' a '], 'language': None},
            {'identifier': 'l', 'title': 'ж' * 301, 'language': 'English'}]
    queries = [['', ''], ['Ночи) OR collection:*', 'ru'], ['a b c d e f g h i j', 'de'], ["d'Artagnan_1 é e\u0301 ²Ⓐ", 'fr'],
               ['ΣΊΣΥΦΟΣ', 'en']]

    def mp3(name, **fields):
        return {'name': name, **fields}
    items = [
        {'metadata': {'title': ['T', 'U'], 'creator': 'A', 'language': ['eng']}, 'files': [
            mp3('10-b.mp3', format='64Kbps MP3', length='05:52'), mp3('2-a.mp3', format='64Kbps MP3', length='1:02:03'),
            mp3('2-A.MP3', format='64Kbps MP3', title=' x '), mp3('02-a.mp3', format='64Kbps MP3', title=['y']),
            mp3('d/1.mp3', format='64Kbps MP3'), mp3('d10/1.mp3', format='64Kbps MP3'), mp3('d9/01.mp3', format='64Kbps MP3'),
            mp3('Я2.mp3', format='64Kbps MP3'), mp3('я10.mp3', format='64Kbps MP3'), mp3('', format='64Kbps MP3'),
            mp3('99999999999999999999998.mp3', format='64Kbps MP3'), mp3('99999999999999999999997.mp3', format='64Kbps MP3'),
            mp3('x.mp3', source='original'), {'format': '64Kbps MP3'}]},
        {'files': [mp3('b.mp3', source='original', length=12), mp3('a.mp3', source='original'), mp3('c.mp3', source='x')]},
        {'metadata': {}, 'files': [mp3('c.mp3', length=None), mp3('B.mp3', source='x', title='ж' * 201), mp3('z.ogg')]},
    ]
    lengths = ['1496.5', '24:56', '1:02:03', '', 'x', '1:x', '0.25', '0.35', '2.45', '1496.54', ' 5 ', '-1', '1::2', '1e2', 0, 7,
               12.36, None]
    real_get = server.http_get
    try:
        save('store', {
            'opds': [[xml, lang, server.parse_opds(xml.encode(), lang)] for xml in feeds for lang in ('', 'ru')],
            'catalog': {'csv': out.getvalue(), 'searches': [[*s, server.catalog_search(*s)] for s in searches]},
            'wikisource': [[r, with_reply(r, lambda: server.wikisource_search('q', 'ru'))[0]] for r in wikisource],
            'archive_search': [[{'response': {'numFound': n, 'docs': docs}}, lang, page, with_reply(
                {'response': {'numFound': n, 'docs': docs}}, lambda: server.audio_search('', lang, page))[0]]
                for n, lang, page in ((25, '', 1), (26, 'fr', 1), (60, '', 3))],
            'archive_query': [[q, lang, server.urllib.parse.parse_qs(with_reply(
                {'response': {'numFound': 0, 'docs': []}}, lambda: server.audio_search(q, lang, 1))[1].split('?')[1])['q'][0]]
                for q, lang in queries],
            'archive_tracks': [[item, list(with_reply(item, lambda: server.audio_tracks('some-id'))[0])] for item in items],
            'seconds': [[length, server.seconds(length)] for length in lengths],
        })
    finally:
        server.http_get = real_get


if __name__ == '__main__':
    lookup()
    store()
    claude_request()
    for path in sorted(OUT.iterdir()):
        print(path.relative_to(ROOT), path.stat().st_size, 'bytes')
