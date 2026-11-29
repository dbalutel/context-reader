"""Server self-check: .venv/bin/python -m unittest discover tests  (no network needed)."""
import http.cookiejar
import io
import json
import os
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
os.environ['READER_DATA'] = tempfile.mkdtemp()
import server  # noqa: E402


class Client:
    """One browser: keeps its own session cookie."""

    def __init__(self, base):
        self.base = base
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()))

    def req(self, method, path, body=None, headers=None):
        data = json.dumps(body).encode() if isinstance(body, dict) else body
        r = urllib.request.Request(self.base + path, data=data, method=method, headers=headers or {})
        try:
            with self.opener.open(r) as res:
                raw = res.read()
                is_json = res.headers.get_content_type() == 'application/json' and raw
                return res.status, (json.loads(raw) if is_json else raw), res.headers
        except urllib.error.HTTPError as e:
            raw = e.read()
            e.close()
            return e.code, (json.loads(raw) if raw else None), e.headers

    def upload(self, name='My Book.epub', data=b'PK\x03\x04 fake epub'):
        return self.req('POST', '/api/books', data, {'X-Filename': urllib.request.quote(name)})


class ServerTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        for d in (server.BOOKS, server.COVERS):
            d.mkdir(parents=True, exist_ok=True)
        # start with no accounts: other test modules share this data dir
        server.save_json(server.USERS, {})
        server.save_json(server.SESSIONS, {})
        # a book uploaded before accounts existed: the first account adopts it
        server.save_lib({'0123456789abcdef': {'id': '0123456789abcdef', 'filename': 'old.epub', 'file': 'old.epub',
                                              'size': 1, 'added': 1, 'title': 'Old', 'author': '', 'hasCover': False}})
        cls.httpd = ThreadingHTTPServer(('127.0.0.1', 0), server.Handler)
        cls.base = f'http://127.0.0.1:{cls.httpd.server_address[1]}'
        threading.Thread(target=cls.httpd.serve_forever, daemon=True).start()
        cls.ann = Client(cls.base)
        code, body, headers = cls.ann.req('POST', '/api/auth/register', {'name': 'Ann', 'password': 'secret1'})
        assert code == 200, body
        cls.cookie_header = headers['Set-Cookie']

    @classmethod
    def tearDownClass(cls):
        cls.httpd.shutdown()
        cls.httpd.server_close()

    def test_book_lifecycle(self):
        c = self.ann
        code, meta, _ = c.upload()
        self.assertEqual(code, 201)
        self.assertEqual(meta['title'], 'My Book')
        book_id = meta['id']

        code, meta, _ = c.req('PATCH', f'/api/books/{book_id}', {
            'title': 'Real Title', 'targetLang': 'de', 'fraction': 0.5, 'hasCover': 'yes',
            'file': '../../etc/passwd', 'owner': 'someone-else'})
        self.assertEqual(code, 200)
        self.assertEqual((meta['title'], meta['targetLang'], meta['fraction']), ('Real Title', 'de', 0.5))
        self.assertFalse(meta['hasCover'], 'wrong types are ignored')
        self.assertTrue(meta['file'].startswith(book_id), 'file is not editable')
        self.assertNotEqual(meta['owner'], 'someone-else', 'owner is not editable')

        code, body, _ = c.req('GET', f'/api/books/{book_id}/file')
        self.assertEqual((code, body), (200, b'PK\x03\x04 fake epub'))

        self.assertEqual(c.req('PUT', f'/api/books/{book_id}/cover', b'not an image')[0], 415)
        self.assertEqual(c.req('PUT', f'/api/books/{book_id}/cover', b'\x89PNG....')[0], 204)
        code, _, headers = c.req('GET', f'/api/books/{book_id}/cover')
        self.assertEqual((code, headers['Content-Type']), (200, 'image/png'))

        code, books, _ = c.req('GET', '/api/books')
        self.assertIn(book_id, [b['id'] for b in books])

        self.assertEqual(c.req('DELETE', f'/api/books/{book_id}')[0], 204)
        self.assertEqual(c.req('GET', f'/api/books/{book_id}/file')[0], 404)
        self.assertFalse(any(server.BOOKS.glob(f'{book_id}*')))

    def test_accounts(self):
        self.assertIn('HttpOnly', self.cookie_header)
        self.assertIn('SameSite=Lax', self.cookie_header)
        anon = Client(self.base)
        self.assertEqual(anon.req('GET', '/api/books')[0], 401)
        self.assertEqual(anon.req('POST', '/api/lookup', {'text': 'x', 'target': 'de'})[0], 401)
        self.assertEqual(anon.req('GET', '/api/auth/me')[0], 401)
        self.assertEqual(anon.req('GET', '/api/config')[0], 200)

        self.assertEqual(anon.req('POST', '/api/auth/register', {'name': 'ann', 'password': 'whatever1'})[0], 409)
        self.assertEqual(anon.req('POST', '/api/auth/register', {'name': '<script>', 'password': 'whatever1'})[0], 400)
        self.assertEqual(anon.req('POST', '/api/auth/register', {'name': 'Bob', 'password': '123'})[0], 400)
        self.assertEqual(anon.req('POST', '/api/auth/login', {'name': 'Ann', 'password': 'wrong'})[0], 401)

        code, body, _ = anon.req('POST', '/api/auth/login', {'name': 'ANN', 'password': 'secret1'})
        self.assertEqual((code, body['user']['name']), (200, 'Ann'))
        self.assertEqual(anon.req('GET', '/api/auth/me')[1]['user']['name'], 'Ann')
        self.assertEqual(anon.req('POST', '/api/auth/logout')[0], 204)
        self.assertEqual(anon.req('GET', '/api/auth/me')[0], 401)
        stored = json.dumps(server.load_json(server.USERS)) + json.dumps(server.load_json(server.SESSIONS))
        self.assertNotIn('secret1', stored)

    def test_libraries_are_private(self):
        code, books, _ = self.ann.req('GET', '/api/books')
        self.assertIn('0123456789abcdef', [b['id'] for b in books], 'first account adopts existing books')
        _, meta, _ = self.ann.upload('Ann only.txt', b'hello')

        bob = Client(self.base)
        self.assertEqual(bob.req('POST', '/api/auth/register', {'name': 'Bob', 'password': 'secret2'})[0], 200)
        self.assertEqual(bob.req('GET', '/api/books')[1], [])
        for method, path in (('GET', f'/api/books/{meta["id"]}'), ('GET', f'/api/books/{meta["id"]}/file'),
                             ('PATCH', f'/api/books/{meta["id"]}'), ('DELETE', f'/api/books/{meta["id"]}')):
            self.assertEqual(bob.req(method, path, {} if method == 'PATCH' else None)[0], 404, path)
        self.assertEqual(self.ann.req('GET', f'/api/books/{meta["id"]}/file')[1], b'hello')

    def test_rejects_bad_uploads(self):
        self.assertEqual(self.ann.upload('virus.exe')[0], 415)
        self.assertEqual(self.ann.upload('empty.epub', b'')[0], 413)
        code, meta, _ = self.ann.upload('../../evil.fb2.zip')
        self.assertEqual(code, 201)
        self.assertEqual(meta['file'], meta['id'] + '.fb2.zip')

    def test_ids_and_paths_are_validated(self):
        c = self.ann
        self.assertEqual(c.req('GET', '/api/books/../../server.py')[0], 404)
        self.assertEqual(c.req('GET', '/api/books/zzzz/file')[0], 404)
        self.assertEqual(c.req('GET', '/%2e%2e/server.py')[0], 404)
        code, body, headers = c.req('GET', '/')
        self.assertEqual(code, 200)
        self.assertIn("script-src 'self'", headers['Content-Security-Policy'])

    def test_lookup_keeps_lines_and_limits_targets(self):
        c = self.ann
        server.AI_ENABLED = True
        self.assertEqual(c.req('POST', '/api/lookup', {'text': '', 'target': 'de'})[0], 400)
        self.assertEqual(c.req('POST', '/api/lookup', {'text': 'hi', 'target': 'es'})[0], 400)
        self.assertEqual(c.req('POST', '/api/lookup', b'not json')[0], 400)
        self.assertEqual(c.req('POST', '/api/lookup', {'text': 'x' * 1001, 'target': 'de'})[0], 400)  # too long

        calls = []

        def fake_claude(lines, context, source, target, title, author, on_partial=None):
            calls.append((lines, context, target, title))
            merged = lines == ['a', 'b', 'c', 'd']  # simulate the model merging lines
            return {
                'detected_language': 'en',
                'translation_lines': ['merged'] if merged else [f'[{target}] {l}' if l else '' for l in lines],
                'sentence_translation': f'[{target}] {context}' if context else '',
                'explanation': 'idiom: to die' if lines == ['bucket'] else '',
                'dictionary': {'lemma': 'bucket', 'part_of_speech': 'noun', 'other_senses': ['pail', 'a lot', 'x', 'y']}
                if lines == ['bucket'] else {'lemma': '', 'part_of_speech': '', 'other_senses': []},
            }
        def google_down(*a):
            raise OSError('offline')
        orig, orig_g = server.ask_claude, server.google_translate
        server.ask_claude, server.google_translate = fake_claude, google_down  # short text falls back to Claude
        server._lookups.clear()
        try:
            code, res, _ = c.req('POST', '/api/lookup', {
                'text': 'bucket', 'context': 'He kicked\nthe bucket.', 'target': 'de', 'title': 'Book'})
            code2, res2, _ = c.req('POST', '/api/lookup', {
                'text': 'First  line\r\nsecond line\n\n\n\nNew   paragraph', 'context': 'ignored', 'target': 'ru'})
            code3, res3, _ = c.req('POST', '/api/lookup', {'text': 'a\nb\nc\nd', 'target': 'ro'})
        finally:
            server.ask_claude, server.google_translate = orig, orig_g
        self.assertEqual(code, 200)
        self.assertEqual(res['translation'], '[de] bucket')
        self.assertEqual(res['contextTranslation'], '[de] He kicked the bucket.')
        self.assertEqual(res['explanation'], 'idiom: to die')
        self.assertEqual(res['definitions'], [{'pos': 'bucket · noun', 'defs': ['pail', 'a lot', 'x']}])
        self.assertEqual(calls[0][3], 'Book')

        self.assertEqual(code2, 200)
        self.assertEqual(calls[1][0], ['First line', 'second line', '', 'New paragraph'])
        self.assertEqual(calls[1][1], '', 'multi-line selections skip the sentence')
        self.assertEqual(res2['translation'], '[ru] First line\n[ru] second line\n\n[ru] New paragraph')
        self.assertIsNone(res2['contextTranslation'])
        self.assertIsNone(res2['explanation'])
        self.assertEqual(res2['definitions'], [])

        self.assertEqual((code3, res3['translation']), (200, 'merged'), 'line-count mismatch keeps the text')

    def test_short_lookup_uses_google_and_stream(self):
        c = self.ann
        gcalls = []

        def fake_google(texts, source, target):
            gcalls.append(texts)
            return [(f'<{target}> {t}', 'en') for t in texts]

        def fake_claude(lines, context, source, target, title, author, on_partial=None):
            on_partial({'translation_lines': ['Halb']})
            on_partial({'translation_lines': ['Halb fertig'], 'explanation': 'Ex'})
            return {'detected_language': 'en', 'translation_lines': ['Halb fertig.'], 'sentence_translation': '',
                    'explanation': 'Ex.', 'dictionary': {'lemma': '', 'part_of_speech': '', 'other_senses': []}}
        orig, orig_g = server.ask_claude, server.google_translate
        server.ask_claude, server.google_translate = fake_claude, fake_google
        server._lookups.clear()
        try:
            code, res, _ = c.req('POST', '/api/lookup', {'text': 'two words', 'context': 'It has two words.', 'target': 'de'})
            code2, raw, headers = c.req('POST', '/api/lookup', {'text': 'half done now', 'target': 'de', 'stream': True})
        finally:
            server.ask_claude, server.google_translate = orig, orig_g
        self.assertEqual((code, res['translation'], res['contextTranslation'], res['provider']),
                         (200, '<de> two words', '<de> It has two words.', 'Google Translate'))
        self.assertEqual(gcalls, [['two words', 'It has two words.']])
        self.assertEqual(code2, 200)
        self.assertEqual(headers.get_content_type(), 'application/x-ndjson')
        msgs = [json.loads(line) for line in raw.decode().splitlines()]
        self.assertEqual([m['partial']['translation'] for m in msgs[:-1]], ['Halb', 'Halb fertig'])
        self.assertEqual(msgs[-1]['result']['translation'], 'Halb fertig.')

    def test_lookup_without_key(self):
        server.AI_ENABLED = False
        try:
            code, body, _ = self.ann.req('POST', '/api/lookup', {'text': 'more than two words', 'target': 'de'})
        finally:
            server.AI_ENABLED = True
        self.assertEqual(code, 503)
        self.assertIn('API key', body['error'])

    def test_response_json_skips_declined_text(self):
        from types import SimpleNamespace as B
        blocks = [B(type='thinking'), B(type='text', text='{"partial'), B(type='fallback'), B(type='text', text='{"ok": 1}')]
        self.assertEqual(server.response_json(blocks), {'ok': 1})
        self.assertEqual(server.response_json([B(type='text', text='{"a": '), B(type='text', text='2}')]), {'a': 2})

    def test_parse_opds(self):
        xml = b"""<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom">
          <link rel="next" href="/ebooks/search.opds/?start_index=26"/>
          <entry><id>https://www.gutenberg.org/ebooks/author/136.opds</id><title>Authors</title></entry>
          <entry><id>https://www.gutenberg.org/ebooks/22367.opds</id><title>Die Verwandlung (German)</title><content>Franz Kafka</content></entry>
          <entry><id>https://www.gutenberg.org/ebooks/1342.opds</id><title>Pride and Prejudice</title><content>Jane Austen</content></entry>
        </feed>"""
        self.assertEqual(server.parse_opds(xml, ''), {'more': True, 'books': [
            {'id': 22367, 'source': 'gutenberg:22367', 'title': 'Die Verwandlung', 'language': 'de', 'author': 'Franz Kafka'},
            {'id': 1342, 'source': 'gutenberg:1342', 'title': 'Pride and Prejudice', 'language': 'en', 'author': 'Jane Austen'}]})

    def test_wikisource_search_keeps_whole_works(self):
        reply = json.dumps({'query': {'pages': [
            {'title': 'Пиковая дама', 'index': 1, 'pageprops': {'disambiguation': ''}},
            {'title': 'ЭСБЕ/Давыдов', 'index': 2},
            {'title': 'Война и мир (Толстой)', 'index': 4},
            {'title': 'Садко (А. К. Толстой; перевод)', 'index': 3},
            {'title': 'Указ Президента', 'index': 5}]}}).encode()
        urls = []
        orig = server.http_get
        server.http_get = lambda url, timeout=20: urls.append(url) or io.BytesIO(reply)
        server._store_cache.clear()
        try:
            books = server.wikisource_search('толстой', 'ru')
        finally:
            server.http_get = orig
        self.assertTrue(urls[0].startswith('https://ru.wikisource.org/w/api.php?'))
        self.assertEqual([(b['title'], b['author'], b['source']) for b in books], [
            ('Садко', 'А. К. Толстой', 'wikisource:ru:Садко (А. К. Толстой; перевод)'),
            ('Война и мир', 'Толстой', 'wikisource:ru:Война и мир (Толстой)'),
            ('Указ Президента', '', 'wikisource:ru:Указ Президента')])

    def test_gutenberg_down_falls_back_to_the_mirror(self):
        import csv as csvmod
        import gzip
        rows = [['Text#', 'Type', 'Issued', 'Title', 'Language', 'Authors'],
                ['2229', 'Text', '2000-01-01', 'Faust: Der Tragödie erster Teil', 'de',
                 'Goethe, Johann Wolfgang von, 1749-1832; Taylor, Bayard [Translator]'],
                ['14591', 'Text', '2005-01-01', 'Faust: A Tragedy\nPart 1', 'en', 'Goethe, Johann Wolfgang von, 1749-1832'],
                ['19506', 'Sound', '2006-01-01', 'Faust (audio)', 'de', 'Goethe'],
                ['30', 'Text', '1990-01-01', 'Kinder- und Hausmärchen', 'de; en', 'Grimm, Jacob, 1785-1863'],
                ['10', 'Text', '1990-01-01', 'The Story of Faust', 'en', 'Anonymous']]
        buf = io.StringIO()
        csvmod.writer(buf).writerows(rows)
        urls = []

        def fake_get(url, timeout=20):
            urls.append(url)
            if url.startswith(server.GUTENBERG):
                raise urllib.error.HTTPError(url, 503, 'Service Unavailable', {}, None)
            if url.endswith('pg_catalog.csv.gz'):
                return io.BytesIO(gzip.compress(buf.getvalue().encode()))
            if url.endswith('pg2229-images-3.epub'):
                raise urllib.error.HTTPError(url, 404, 'Not Found', {}, None)
            return io.BytesIO(b'PK\x03\x04 epub')
        orig = server.http_get
        server.http_get = fake_get
        server._store_cache.clear()
        server.CATALOG.unlink(missing_ok=True)
        try:
            with self.assertRaises(FileNotFoundError, msg='no catalog yet: the search fails fast, never downloads'):
                server.store_search('faust', '', 1)
            server.refresh_catalog()
            server.refresh_catalog()  # fresh: not downloaded again
            self.assertEqual(sum(u.endswith('pg_catalog.csv.gz') for u in urls), 2, 'gutenberg.org, then the mirror')
            urls.clear()
            server._gutenberg_down_until = 0
            faust = server.store_search('FAUST goethe', '', 1)
            down = len(urls)
            german = server.store_search('', 'de', 1)
            ranked = server.store_search('faust', '', 1)
            self.assertEqual(len(urls), down, 'gutenberg.org is skipped for a while after it fails')
            dest = Path(os.environ['READER_DATA']) / 'mirror.epub'
            server.download_epub(2229, dest)
        finally:
            server.http_get = orig
            server._gutenberg_down_until = 0
            server.CATALOG.unlink(missing_ok=True)
        self.assertEqual([(b['id'], b['title'], b['author'], b['language']) for b in faust['books']], [
            (2229, 'Faust: Der Tragödie erster Teil', 'Goethe, Johann Wolfgang von', 'de'),
            (14591, 'Faust: A Tragedy Part 1', 'Goethe, Johann Wolfgang von', 'en')])
        self.assertEqual([b['id'] for b in german['books']], [30, 2229], 'lowest numbers first, audio left out')
        self.assertEqual([b['id'] for b in ranked['books']], [2229, 14591, 10], 'titles starting with the query first')
        self.assertEqual(dest.read_bytes(), b'PK\x03\x04 epub')
        self.assertEqual(urls[-2:], [server.GUTENBERG + '/cache/epub/2229/pg2229-images.epub',
                                     server.GUTENBERG_MIRROR + '/cache/epub/2229/pg2229-images.epub'],
                         'a 404 tries the next format; a 503 tries the mirror')

    def test_store_add_and_search(self):
        c = self.ann
        self.assertEqual(c.req('GET', '/api/store?lang=xx')[0], 400)
        self.assertEqual(c.req('POST', '/api/store/abc', {})[0], 404)
        self.assertEqual(Client(self.base).req('GET', '/api/store')[0], 401)

        downloads = []

        def fake_download(gid, dest):
            downloads.append(gid)
            dest.write_bytes(b'PK\x03\x04 epub')
        orig = server.download_epub, server.store_cover, server.store_search, server.wikisource_search
        server.wikisource_search = lambda q, lang: []
        server.download_epub = fake_download
        server.store_cover = lambda gid: b'\xff\xd8 jpeg'
        server.store_search = lambda q, lang, page: {'more': False, 'books': [
            {'id': 98765, 'source': 'gutenberg:98765', 'title': 'T', 'language': 'en', 'author': 'A'},
            {'id': 1, 'source': 'gutenberg:1', 'title': 'U', 'language': 'en', 'author': ''}]}
        try:
            code, meta, _ = c.req('POST', '/api/store/98765', {'title': 'Faust', 'author': 'Goethe', 'language': 'de'})
            code2, again, _ = c.req('POST', '/api/store/98765', {'title': 'Faust'})
            _, found, _ = c.req('GET', '/api/store?q=faust&lang=de')
            _, cover, headers = c.req('GET', '/api/store/98765/cover')
        finally:
            server.download_epub, server.store_cover, server.store_search, server.wikisource_search = orig
        self.assertEqual(code, 201)
        self.assertEqual((meta['title'], meta['author'], meta['language'], meta['source'], meta['hasCover']),
                         ('Faust', 'Goethe', 'de', 'gutenberg:98765', True))
        self.assertEqual((code2, again['id']), (200, meta['id']), 'adding twice returns the same book')
        self.assertEqual(downloads, [98765])
        self.assertEqual([b['owned'] for b in found['books']], [True, False])
        self.assertEqual((cover, headers['Content-Type']), (b'\xff\xd8 jpeg', 'image/jpeg'))
        self.assertEqual(c.req('GET', f'/api/books/{meta["id"]}/file')[1], b'PK\x03\x04 epub')

    def test_wikisource_books_in_store(self):
        c = self.ann
        ws_book = {'id': 'Война и мир (Толстой)', 'source': 'wikisource:ru:Война и мир (Толстой)', 'title': 'Война и мир',
                   'author': 'Толстой', 'language': 'ru', 'provider': 'Wikisource'}
        gb_book = {'id': 7, 'source': 'gutenberg:7', 'title': 'G', 'language': 'ru', 'author': ''}
        searched, fetched = [], []

        def fake_ws_download(lang, page, dest):
            fetched.append((lang, page))
            dest.write_bytes(b'PK\x03\x04 ws epub')
        orig = server.store_search, server.wikisource_search, server.download_wikisource
        server.store_search = lambda q, lang, page: {'more': True, 'books': [gb_book]}
        server.wikisource_search = lambda q, lang: searched.append((q, lang)) or [ws_book]
        server.download_wikisource = fake_ws_download
        try:
            _, ru, _ = c.req('GET', '/api/store?q=%D0%BC%D0%B8%D1%80&lang=ru')
            _, ru2, _ = c.req('GET', '/api/store?q=%D0%BC%D0%B8%D1%80&lang=ru&page=2')
            _, de, _ = c.req('GET', '/api/store?q=faust&lang=de')
            _, browse, _ = c.req('GET', '/api/store?lang=ru')
            code, meta, _ = c.req('POST', '/api/store/wikisource', {'lang': 'ru', 'page': ws_book['id'], 'title': 'Война и мир', 'author': 'Толстой'})
            code2, again, _ = c.req('POST', '/api/store/wikisource', {'lang': 'ru', 'page': ws_book['id']})
            _, owned, _ = c.req('GET', '/api/store?q=%D0%BC%D0%B8%D1%80&lang=ru')
            bad = [c.req('POST', '/api/store/wikisource', body)[0] for body in (
                {'lang': 'xx', 'page': 'Hamlet'}, {'lang': 'ru', 'page': ''}, {'lang': 'ru', 'page': 'ЭСБЕ/Давыдов'})]
        finally:
            server.store_search, server.wikisource_search, server.download_wikisource = orig
        self.assertEqual([b['source'] for b in ru['books']], ['gutenberg:7', ws_book['source']], 'Gutenberg first, then Wikisource')
        self.assertTrue(ru['more'])
        self.assertEqual([b['source'] for b in de['books']], ['gutenberg:7', ws_book['source']], 'every language')
        self.assertEqual([b['source'] for b in ru2['books'] + browse['books']], ['gutenberg:7'] * 2,
                         'Wikisource only on the first page of a search')
        self.assertEqual(searched, [('мир', 'ru'), ('faust', 'de'), ('мир', 'ru')])
        self.assertEqual(code, 201)
        self.assertEqual((meta['title'], meta['author'], meta['language'], meta['source']),
                         ('Война и мир', 'Толстой', 'ru', ws_book['source']))
        self.assertEqual((code2, again['id']), (200, meta['id']), 'adding twice returns the same book')
        self.assertEqual(fetched, [('ru', ws_book['id'])])
        self.assertEqual([b['owned'] for b in owned['books']], [False, True])
        self.assertEqual(bad, [400, 400, 400])
        self.assertEqual(c.req('GET', f'/api/books/{meta["id"]}/file')[1], b'PK\x03\x04 ws epub')

    def test_audio_search_and_tracks_parse_the_archive(self):
        search = json.dumps({'response': {'numFound': 30, 'docs': [
            {'identifier': 'white_nights_librivox', 'title': 'Белые ночи', 'creator': ['Fyodor Dostoevsky'], 'language': 'rus'},
            {'identifier': '../evil', 'title': 'skipped'}]}}).encode()
        meta = json.dumps({'metadata': {'title': 'Белые ночи', 'creator': 'Fyodor Dostoevsky', 'language': ['rus']}, 'files': [
            {'name': '10-morning.mp3', 'format': 'VBR MP3', 'source': 'original', 'length': '352.67'},
            {'name': '10-morning_64kb.mp3', 'format': '64Kbps MP3', 'title': 'Morning', 'length': '05:52'},
            {'name': '2-night_64kb.mp3', 'format': '64Kbps MP3', 'length': '1:02:03'},
            {'name': 'cover.jpg', 'format': 'JPEG'}]}).encode()
        urls = []
        orig = server.http_get
        server.http_get = lambda url, timeout=20: urls.append(url) or io.BytesIO(search if 'advancedsearch' in url else meta)
        server._store_cache.clear()
        try:
            found = server.audio_search('ночи) OR collection:*', 'ru', 1)
            tracks, info = server.audio_tracks('white_nights_librivox')
        finally:
            server.http_get = orig
        query = urllib.parse.parse_qs(urllib.parse.urlsplit(urls[0]).query)['q'][0]
        self.assertIn('language:(rus OR Russian)', query)
        self.assertTrue(query.endswith('AND (title:ночи OR creator:ночи) AND (title:or OR creator:or) AND (title:collection OR creator:collection)'),
                        'only words reach the search syntax')
        self.assertEqual(found, {'more': True, 'books': [{'id': 'white_nights_librivox', 'source': 'archive:white_nights_librivox',
                                 'kind': 'audio', 'title': 'Белые ночи', 'author': 'Fyodor Dostoevsky', 'language': 'ru'}]})
        self.assertEqual(tracks, [{'name': '2-night_64kb.mp3', 'title': '2-night_64kb', 'duration': 3723.0},
                                  {'name': '10-morning_64kb.mp3', 'title': 'Morning', 'duration': 352.0}],
                         'the 64 kbps copies, in natural order')
        self.assertEqual(info, {'title': 'Белые ночи', 'author': 'Fyodor Dostoevsky', 'language': 'ru'})

    def test_audiobooks_in_library(self):
        c = self.ann
        tracks = [{'name': '1.mp3', 'title': 'One', 'duration': 60.0}, {'name': '2.mp3', 'title': 'Two', 'duration': 30.0}]
        fetched = []
        orig = server.audio_search, server.audio_tracks, server.audio_cover
        server.audio_search = lambda q, lang, page: {'more': False, 'books': [
            {'id': 'onegin', 'source': 'archive:onegin', 'kind': 'audio', 'title': 'Онегин', 'author': 'Пушкин', 'language': 'ru'}]}
        server.audio_tracks = lambda ident: fetched.append(ident) or (tracks, {'title': 'Онегин', 'author': 'Пушкин', 'language': 'ru'})
        server.audio_cover = lambda ident: b'\xff\xd8 jpeg'
        try:
            _, before, _ = c.req('GET', '/api/store/audio?lang=ru')
            code, meta, _ = c.req('POST', '/api/store/audio', {'id': 'onegin'})
            code2, again, _ = c.req('POST', '/api/store/audio', {'id': 'onegin'})
            _, after, _ = c.req('GET', '/api/store/audio?lang=ru')
            bad = [c.req('POST', '/api/store/audio', {'id': i})[0] for i in ('', '../x', 'a/b', 'x' * 101)]
            bad.append(c.req('GET', '/api/store/audio?lang=xx')[0])
        finally:
            server.audio_search, server.audio_tracks, server.audio_cover = orig
        self.assertEqual(([b['owned'] for b in before['books']], [b['owned'] for b in after['books']]), ([False], [True]))
        self.assertEqual(code, 201)
        self.assertEqual((meta['kind'], meta['source'], meta['archiveId'], meta['title'], meta['language'], meta['tracks'], meta['hasCover']),
                         ('audio', 'archive:onegin', 'onegin', 'Онегин', 'ru', tracks, True))
        self.assertEqual((code2, again['id'], fetched), (200, meta['id'], ['onegin']), 'adding twice returns the same audiobook')
        self.assertEqual(bad, [400] * 5)
        book = f'/api/books/{meta["id"]}'
        self.assertEqual(c.req('GET', book + '/cover')[1], b'\xff\xd8 jpeg')
        self.assertEqual(c.req('GET', book + '/file')[0], 404, 'the audio is not on this server')
        _, patched, _ = c.req('PATCH', book, {'track': 1, 'position': 12.5, 'fraction': 0.8})
        self.assertEqual((patched['track'], patched['position'], patched['fraction']), (1, 12.5, 0.8))
        self.assertEqual(c.req('DELETE', book)[0], 204)
        self.assertEqual(c.req('GET', book)[0], 404)

    def test_clean_patch_types(self):
        self.assertEqual(server.clean_patch({'fraction': True, 'hasCover': 1, 'cfi': None}), {'cfi': None})


if __name__ == '__main__':
    unittest.main()
