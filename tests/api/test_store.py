"""Free books (Gutenberg, its mirror, Wikisource) and audiobooks (the Internet Archive)."""
import csv
import gzip
import io
import json
import os
import socket
import time
from urllib.parse import quote

from .fakes import DROP, Response
from .support import ApiTest, Client

EPUB = Response(200, [b'PK\x03\x04 epub'])
JPEG = b'\xff\xd8 jpeg'
OPDS = """<?xml version="1.0"?><feed xmlns="http://www.w3.org/2005/Atom">
  <link rel="next" href="/ebooks/search.opds/?start_index=26"/>
  <entry><id>https://www.gutenberg.org/ebooks/author/136.opds</id><title>Authors</title></entry>
  <entry><id>https://www.gutenberg.org/ebooks/22367.opds</id><title> Die Verwandlung (German)</title><content>Franz Kafka </content></entry>
  <entry><id>https://www.gutenberg.org/ebooks/1342.opds</id><title>Pride &amp; Prejudice (Illustrated)</title><content>Jane Austen</content></entry>
  <entry><id>https://www.gutenberg.org/ebooks/7.opds</id><title>No author</title></entry>
</feed>"""
UNREACHABLE = {'error': 'Project Gutenberg could not be reached. Try again in a moment.'}


def opds(*books):
    entries = ''.join(f'<entry><id>https://www.gutenberg.org/ebooks/{gid}.opds</id><title>{title}</title></entry>'
                      for gid, title in books)
    return Response(200, [f'<feed xmlns="http://www.w3.org/2005/Atom">{entries}</feed>'.encode()])


def catalog(*rows):
    out = io.StringIO()
    csv.writer(out).writerows([['Text#', 'Type', 'Issued', 'Title', 'Language', 'Authors'], *rows])
    return Response(200, [gzip.compress(out.getvalue().encode())])


CATALOG = catalog(
    ['2229', 'Text', '2000-01-01', 'Faust: Der Tragödie erster Teil', 'de',
     'Goethe, Johann Wolfgang von, 1749-1832; Taylor, Bayard [Translator]'],
    ['14591', 'Text', '2005-01-01', 'Faust: A Tragedy\nPart 1', 'en', 'Goethe, Johann Wolfgang von, 1749-1832'],
    ['19506', 'Sound', '2006-01-01', 'Faust (audio)', 'de', 'Goethe'],
    ['30', 'Text', '1990-01-01', 'Kinder- und Hausmärchen', 'de; en', 'Grimm, Jacob, 1785-1863'],
    ['10', 'Text', '1990-01-01', 'The Story of Faust', 'en', 'Anonymous'],
    ['bad', 'Text', '1990-01-01', 'No number', 'en', ''],
    ['11', 'Text', '1990-01-01', 'Edited', 'en', 'Somebody [Editor]'],
    ['12', 'Text', '1990-01-01', 'Ancient', 'en', 'Homer, BCE 750?-650?'])
CATALOG_PATH = '/cache/epub/feeds/pg_catalog.csv.gz'


class StoreTest(ApiTest):
    def setUp(self):
        # a new server per test: search results are cached in memory, and so is "gutenberg.org is down"
        self.fakes.reset()
        self.pages = {}  # (service, path) -> Response, for this test; everything else is a 404
        for service in ('gutenberg', 'mirror', 'wikisource', 'wsexport', 'archive'):
            self.fakes.script(service, lambda r: self.pages.get((r.service, r.path), Response(404)))
        self.server = self.fresh()
        self.client = Client(self.server.base)

    def start(self):
        self.server.start()
        self.user = self.client.register('Ann')[0]
        return self

    def search(self, query=''):
        status, body, _ = self.client.req('GET', f'/api/store{query}')
        self.assertEqual(status, 200, body)
        return body

    def wait_for_catalog(self):
        deadline = time.time() + 5
        while not (self.server.data / 'pg_catalog.csv.gz').exists():
            self.assertLess(time.time(), deadline, 'the catalog was not downloaded')
            time.sleep(0.02)

    def book_files(self):
        return list((self.server.data / 'books').iterdir())

    def test_invalid_requests(self):
        self.start()
        for query in ('?lang=xx', '?page=0', '?page=201', '?page=x', '?page=-1'):
            for path in ('/api/store', '/api/store/audio'):
                self.assertEqual(self.client.req('GET', path + query)[:2], (400, {'error': 'invalid store query'}))
        for method, path in (('POST', '/api/store/abc'), ('POST', '/api/store/12345678'), ('GET', '/api/store/5/nope'),
                             ('PUT', '/api/store'), ('GET', '/api/store/5')):
            self.assertEqual(self.client.req(method, path, {} if method == 'POST' else None)[0], 404, (method, path))
        for method, path in (('GET', '/api/store'), ('GET', '/api/store/audio'), ('GET', '/api/store/5/cover'),
                             ('POST', '/api/store/5')):
            self.assertEqual(Client(self.server.base).req(method, path)[0], 401)

    # ---------- Project Gutenberg ----------

    def test_gutenberg_search(self):
        self.start()
        self.pages['gutenberg', '/ebooks/search.opds/'] = Response(200, [OPDS.encode()])
        self.assertEqual(self.search(), {'more': True, 'books': [
            {'id': 22367, 'source': 'gutenberg:22367', 'title': 'Die Verwandlung', 'language': 'de',
             'author': 'Franz Kafka', 'owned': False},
            {'id': 1342, 'source': 'gutenberg:1342', 'title': 'Pride & Prejudice (Illustrated)', 'language': 'en',
             'author': 'Jane Austen', 'owned': False},
            {'id': 7, 'source': 'gutenberg:7', 'title': 'No author', 'language': 'en', 'author': '', 'owned': False}]})
        self.assertEqual(self.search('?lang=ru')['books'][1]['language'], 'ru')
        self.search(f'?q={quote(" Война ")}&lang=ru&page=3')
        requests = self.fakes.sent('gutenberg', '/ebooks/search.opds/')
        self.assertEqual([(r.query.get('query'), r.query['sort_order'], r.query['start_index']) for r in requests],
                         [(None, ['downloads'], ['1']), (['l.ru'], ['downloads'], ['1']),
                          (['Война l.ru'], ['downloads'], ['51'])])
        self.assertEqual(requests[0].headers['user-agent'], 'ContextReader/1.0 (self-hosted e-reader)')
        self.search(f'?q={quote("ВОЙНА")}&lang=ru&page=3')
        self.assertEqual(len(self.fakes.sent('gutenberg', '/ebooks/search.opds/')), 3, 'the cache ignores case')

    def test_add_a_gutenberg_book(self):
        self.start()
        self.pages['gutenberg', '/cache/epub/98765/pg98765-images-3.epub'] = EPUB
        self.pages['gutenberg', '/cache/epub/98765/pg98765.cover.medium.jpg'] = Response(200, [JPEG])
        self.pages['gutenberg', '/ebooks/search.opds/'] = opds((98765, 'T'), (1, 'U'))
        c = self.client
        status, meta, _ = c.req('POST', '/api/store/98765', {'title': 'Faust', 'author': 'Goethe', 'language': 'de'})
        self.assertEqual(status, 201)
        self.assertEqual({k: meta[k] for k in ('title', 'author', 'language', 'source', 'hasCover', 'filename', 'file',
                                               'size', 'owner')},
                         {'title': 'Faust', 'author': 'Goethe', 'language': 'de', 'source': 'gutenberg:98765',
                          'hasCover': True, 'filename': 'pg98765.epub', 'file': meta['id'] + '.epub', 'size': 9,
                          'owner': self.user['id']})
        status, again, _ = c.req('POST', '/api/store/98765', {'title': 'Faust'})
        self.assertEqual((status, again['id']), (200, meta['id']), 'adding twice returns the same book')
        self.assertEqual(len(self.fakes.sent('gutenberg', '.epub')), 1)
        self.assertEqual([b['owned'] for b in self.search('?lang=de')['books']], [True, False])
        self.assertEqual(c.req('GET', f'/api/books/{meta["id"]}/file')[1], b'PK\x03\x04 epub')
        self.assertEqual(c.req('GET', f'/api/books/{meta["id"]}/cover')[1], JPEG)
        status, cover, headers = c.req('GET', '/api/store/98765/cover')
        self.assertEqual((status, cover, headers['Content-Type'], headers['Cache-Control']),
                         (200, JPEG, 'image/jpeg', 'private, max-age=604800'))
        self.assertEqual(len(self.fakes.sent('gutenberg', 'cover')), 1, 'covers are kept on disk')

        other = Client(self.server.base)
        other.register('Bob')
        self.assertEqual(other.req('POST', '/api/store/98765', {})[0], 201, 'each account gets its own copy')

    def test_defaults_and_missing_covers(self):
        self.start()
        self.pages['gutenberg', '/cache/epub/5/pg5.epub'] = EPUB
        status, meta, _ = self.client.req('POST', '/api/store/5', {'language': 'xx'})
        self.assertEqual((status, meta['title'], meta['author'], meta['language'], meta['hasCover']),
                         (201, 'Gutenberg #5', '', '', False))
        self.assertEqual([r.path for r in self.fakes.sent('gutenberg', '.epub')],
                         [f'/cache/epub/5/pg5{v}.epub' for v in ('-images-3', '-images', '')], 'the richest format first')
        for _ in range(2):
            self.assertEqual(self.client.req('GET', '/api/store/5/cover')[:2], (404, {'error': 'no cover'}))
        self.assertEqual(len(self.fakes.sent('gutenberg', 'cover')), 1, '"no cover" is remembered')
        self.assertEqual((self.server.data / 'store-covers/5.jpg').read_bytes(), b'')
        self.assertEqual(self.fakes.sent('mirror', 'cover') + self.fakes.sent('mirror', '.epub'), [],
                         'a 404 does not go to the mirror')

    def test_failed_downloads_leave_nothing(self):
        self.start()
        epub = ('gutenberg', '/cache/epub/6/pg6-images-3.epub')
        failed = (502, {'error': 'This book could not be downloaded from Project Gutenberg.'})
        for response in (Response(404), Response(200, [b'<html>not a book']), Response(200, [b'PK\x03\x04', DROP])):
            self.pages[epub] = response
            self.assertEqual(self.client.req('POST', '/api/store/6', {})[:2], failed)
            self.assertEqual(self.book_files(), [])
        self.assertEqual(self.client.req('GET', '/api/books')[1], [])

    def test_too_large_downloads_are_refused(self):
        self.start()
        chunk = bytes(1_000_000)
        self.pages['gutenberg', '/cache/epub/6/pg6-images-3.epub'] = Response(200, [b'PK\x03\x04', *[chunk] * 101])
        self.assertEqual(self.client.req('POST', '/api/store/6', {})[0], 502)
        self.assertEqual(self.book_files(), [])

    def test_redirects_are_followed(self):
        self.start()
        self.pages['gutenberg', '/cache/epub/8/pg8-images-3.epub'] = Response(
            302, [], {'Location': f'{self.fakes.url}/gutenberg/files/8.epub'})
        self.pages['gutenberg', '/files/8.epub'] = EPUB
        self.assertEqual(self.client.req('POST', '/api/store/8', {})[0], 201)

    def post_and_hang_up(self, path, body):
        """What happens when a phone locks, or Cloudflare gives up after 100 seconds."""
        data, host = json.dumps(body).encode(), self.server.base.removeprefix('http://')
        with socket.create_connection(tuple(host.split(':'))) as sock:
            sock.sendall(f'POST {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {self.client.cookie}\r\n'
                         f'Content-Length: {len(data)}\r\n\r\n'.encode() + data)
            time.sleep(0.5)

    def test_adding_finishes_after_the_browser_disconnects(self):
        self.start()
        slow = Response(200, [b'PK\x03\x04', 1.5, b' epub'])
        self.pages['gutenberg', '/cache/epub/11/pg11-images-3.epub'] = slow
        self.pages['wsexport', '/'] = slow
        self.pages['archive', '/metadata/onegin'] = Response(200, [b'{"files": ', 1.5, b'[{"name": "1.mp3"}]}'])
        self.post_and_hang_up('/api/store/11', {'title': 'Alice'})
        self.post_and_hang_up('/api/store/wikisource', {'lang': 'ru', 'page': 'Hamlet'})
        self.post_and_hang_up('/api/store/audio', {'id': 'onegin'})
        expected = {'gutenberg:11', 'wikisource:ru:Hamlet', 'archive:onegin'}
        deadline = time.time() + 6
        while time.time() < deadline:
            books = {b['source']: b for b in self.client.req('GET', '/api/books')[1]}
            if set(books) == expected:
                break
            time.sleep(0.1)
        self.assertEqual(set(books), expected)
        self.assertEqual(self.client.req('GET', f'/api/books/{books["gutenberg:11"]["id"]}/file')[1], b'PK\x03\x04 epub')

    # ---------- Gutenberg's mirror ----------

    def test_gutenberg_down_falls_back_to_the_mirror(self):
        down = Response(503)
        self.fakes.script('gutenberg', lambda r: self.pages.get((r.service, r.path), down))
        self.start()
        self.fakes.wait_for('mirror', path=CATALOG_PATH)
        self.assertEqual(self.client.req('GET', '/api/store?q=faust')[:2], (502, UNREACHABLE),
                         'no catalog yet: the search fails fast, never downloads')
        self.assertEqual(len(self.fakes.sent('mirror', CATALOG_PATH)), 1)

        self.pages['mirror', CATALOG_PATH] = CATALOG
        self.server.restart()
        self.wait_for_catalog()
        self.assertEqual(len(self.fakes.sent('gutenberg', CATALOG_PATH)), 2, 'gutenberg.org first, then the mirror')
        self.assertEqual(len(self.fakes.sent('mirror', CATALOG_PATH)), 2)
        self.server.restart()  # fresh: not downloaded again
        searches = len(self.fakes.sent('gutenberg', 'search'))
        faust = self.search('?q=FAUST%20goethe')
        german, ranked, page2 = self.search('?lang=de'), self.search('?q=faust'), self.search('?q=faust&page=2')
        self.assertEqual(len(self.fakes.sent('gutenberg', 'search')), searches + 1,
                         'gutenberg.org is skipped for a while after it fails')
        self.assertEqual(len(self.fakes.sent('mirror', CATALOG_PATH)), 2)
        self.assertEqual([(b['id'], b['source'], b['title'], b['author'], b['language']) for b in faust['books']], [
            (2229, 'gutenberg:2229', 'Faust: Der Tragödie erster Teil', 'Goethe, Johann Wolfgang von', 'de'),
            (14591, 'gutenberg:14591', 'Faust: A Tragedy Part 1', 'Goethe, Johann Wolfgang von', 'en')])
        self.assertFalse(faust['more'])
        self.assertEqual([b['id'] for b in german['books']], [30, 2229], 'lowest numbers first, audio left out')
        self.assertEqual([b['id'] for b in ranked['books']], [2229, 14591, 10], 'titles starting with the query first')
        self.assertEqual(page2['books'], [])
        self.assertEqual([b['author'] for b in self.search('?q=edited')['books']], ['Somebody'])
        self.assertEqual([b['author'] for b in self.search('?q=ancient')['books']], ['Homer'])

        # a 404 tries the next format; a 503 tries the mirror
        self.pages['mirror', '/cache/epub/2229/pg2229-images.epub'] = EPUB
        self.pages['mirror', '/cache/epub/2229/pg2229.cover.medium.jpg'] = Response(200, [JPEG])
        status, meta, _ = self.client.req('POST', '/api/store/2229', {})
        self.assertEqual((status, meta['hasCover']), (201, True))
        self.assertEqual([(r.service, r.path.rsplit('/')[-1]) for r in self.fakes.requests if r.path.endswith('.epub')], [
            ('gutenberg', 'pg2229-images-3.epub'), ('mirror', 'pg2229-images-3.epub'),
            ('gutenberg', 'pg2229-images.epub'), ('mirror', 'pg2229-images.epub')])

    def test_catalog_paging(self):
        self.fakes.script('gutenberg', Response(503))
        self.pages['mirror', CATALOG_PATH] = catalog(
            *([str(i), 'Text', '', f'Book {i}', 'en', ''] for i in range(60, 0, -1)))
        self.start()
        self.wait_for_catalog()
        for page, ids, more in ((1, range(1, 26), True), (2, range(26, 51), True), (3, range(51, 61), False)):
            found = self.search(f'?page={page}')
            self.assertEqual(([b['id'] for b in found['books']], found['more']), (list(ids), more))

    def test_old_catalogs_are_replaced(self):
        path = self.server.data / 'pg_catalog.csv.gz'
        path.write_bytes(CATALOG.chunks[0])
        week = 7 * 86400
        os.utime(path, (time.time() - week - 60,) * 2)
        self.fakes.script('gutenberg', lambda r: Response(200, [b'not gzip']) if r.path == CATALOG_PATH else Response(503))
        self.start()
        self.fakes.wait_for('gutenberg', path=CATALOG_PATH)
        self.assertEqual(len(self.search('?q=faust')['books']), 3, 'a bad download leaves the old catalog in use')

        new = catalog(['99', 'Text', '', 'Faust, the new one', 'en', ''])
        self.fakes.script('gutenberg', lambda r: new if r.path == CATALOG_PATH else Response(503))
        self.server.restart()
        deadline = time.time() + 5
        while path.read_bytes() != new.chunks[0] and time.time() < deadline:
            time.sleep(0.02)
        self.assertEqual([b['id'] for b in self.search('?q=faust')['books']], [99])

    # ---------- Wikisource ----------

    def test_wikisource_search(self):
        self.start()
        self.pages['gutenberg', '/ebooks/search.opds/'] = opds((7, 'G'))
        self.pages['wikisource', '/ru/w/api.php'] = Response.json({'query': {'pages': [
            {'title': 'Пиковая дама', 'index': 1, 'pageprops': {'disambiguation': ''}},
            {'title': 'ЭСБЕ/Давыдов', 'index': 2},
            {'title': 'RE:Homeros', 'index': 6},
            {'title': 'Война и мир (Толстой)', 'index': 4},
            {'title': 'Садко (А. К. Толстой; перевод)', 'index': 3},
            {'title': 'Указ Президента', 'index': 5}]}})
        found = self.search(f'?q={quote("толстой")}&lang=ru')
        self.assertEqual(found['books'][0]['source'], 'gutenberg:7', 'Gutenberg first, then Wikisource')
        self.assertEqual(found['books'][1], {
            'id': 'Садко (А. К. Толстой; перевод)', 'source': 'wikisource:ru:Садко (А. К. Толстой; перевод)',
            'title': 'Садко', 'author': 'А. К. Толстой', 'language': 'ru', 'provider': 'Wikisource', 'owned': False})
        self.assertEqual([(b['title'], b['author'], b['source']) for b in found['books'][2:]], [
            ('Война и мир', 'Толстой', 'wikisource:ru:Война и мир (Толстой)'),
            ('Указ Президента', '', 'wikisource:ru:Указ Президента')])
        self.assertEqual(self.fakes.sent('wikisource')[0].query, {
            'action': ['query'], 'generator': ['search'], 'gsrsearch': ['толстой'], 'gsrnamespace': ['0'],
            'gsrlimit': ['30'], 'prop': ['pageprops'], 'ppprop': ['disambiguation'], 'format': ['json'],
            'formatversion': ['2']})

        for query in ('?q=x&lang=ru&page=2', '?lang=ru', '?q=x'):
            self.assertEqual([b['id'] for b in self.search(query)['books']], [7],
                             'Wikisource only on the first page of a search in one language')
        self.assertEqual(len(self.fakes.sent('wikisource')), 1)
        self.pages['wikisource', '/de/w/api.php'] = Response.json({'batchcomplete': True})
        for path, response in (('/de/w/api.php', Response.json({'batchcomplete': True})),
                               ('/ro/w/api.php', Response(500)), ('/fr/w/api.php', Response(200, [b'<html>']))):
            self.pages['wikisource', path] = response
            self.assertEqual([b['id'] for b in self.search(f'?q=faust&lang={path[1:3]}')['books']], [7],
                             "no results, or a failure, still shows Gutenberg's")

    def test_add_a_wikisource_book(self):
        self.start()
        page = 'Война и мир (Толстой)'
        self.pages['wsexport', '/'] = Response(200, [b'PK\x03\x04 ws epub'])
        self.pages['gutenberg', '/ebooks/search.opds/'] = opds((7, 'G'))
        self.pages['wikisource', '/ru/w/api.php'] = Response.json({'query': {'pages': [{'title': page, 'index': 1}]}})
        c = self.client
        status, meta, _ = c.req('POST', '/api/store/wikisource',
                                {'lang': 'ru', 'page': page, 'title': 'Война и мир', 'author': 'Толстой'})
        self.assertEqual((status, meta['title'], meta['author'], meta['language'], meta['source'], meta['filename']),
                         (201, 'Война и мир', 'Толстой', 'ru', f'wikisource:ru:{page}', 'wikisource.epub'))
        status, again, _ = c.req('POST', '/api/store/wikisource', {'lang': 'ru', 'page': page})
        self.assertEqual((status, again['id']), (200, meta['id']), 'adding twice returns the same book')
        self.assertEqual([r.query for r in self.fakes.sent('wsexport')],
                         [{'lang': ['ru'], 'page': [page], 'format': ['epub-3']}])
        self.assertEqual([b['owned'] for b in self.search(f'?q={quote("мир")}&lang=ru')['books']], [False, True])
        self.assertEqual(c.req('GET', f'/api/books/{meta["id"]}/file')[1], b'PK\x03\x04 ws epub')
        for body in ({'lang': 'xx', 'page': 'Hamlet'}, {'lang': 'ru', 'page': ''}, {'lang': 'ru', 'page': 'ЭСБЕ/Давыдов'},
                     {'lang': 'ru', 'page': 'я' * 256}, {}):
            self.assertEqual(c.req('POST', '/api/store/wikisource', body)[:2], (400, {'error': 'invalid Wikisource page'}))
        self.pages['wsexport', '/'] = Response(500)
        self.assertEqual(c.req('POST', '/api/store/wikisource', {'lang': 'ru', 'page': 'я' * 255})[:2],
                         (502, {'error': 'This book could not be downloaded from Wikisource.'}))

    # ---------- audiobooks ----------

    def test_audio_search(self):
        self.start()
        self.pages['archive', '/advancedsearch.php'] = Response.json({'response': {'numFound': 30, 'docs': [
            {'identifier': 'white_nights_librivox', 'title': 'Белые ночи', 'creator': ['Fyodor Dostoevsky', 'x'],
             'language': 'rus'},
            {'identifier': '../evil', 'title': 'skipped'},
            {'identifier': 'untitled', 'title': [], 'language': ['Klingon', 'German']}]}})
        status, found, _ = self.client.req('GET', f'/api/store/audio?q={quote("Ночи) OR collection:*")}&lang=ru')
        self.assertEqual((status, found), (200, {'more': True, 'books': [
            {'id': 'white_nights_librivox', 'source': 'archive:white_nights_librivox', 'kind': 'audio',
             'title': 'Белые ночи', 'author': 'Fyodor Dostoevsky', 'language': 'ru', 'owned': False},
            {'id': 'untitled', 'source': 'archive:untitled', 'kind': 'audio', 'title': 'untitled', 'author': '',
             'language': 'de', 'owned': False}]}))
        query = self.fakes.sent('archive')[0].query
        self.assertEqual({k: v for k, v in query.items() if k != 'q'}, {
            'fl[]': ['identifier', 'title', 'creator', 'language'], 'sort[]': ['downloads desc'], 'rows': ['25'],
            'page': ['1'], 'output': ['json']})
        self.assertEqual(query['q'], [
            'mediatype:audio AND (collection:librivoxaudio OR (licenseurl:* AND (subject:audiobook OR '
            'subject:аудиокнига OR collection:audio_bookspoetry))) AND language:(rus OR Russian) AND '
            '(title:ночи OR creator:ночи) AND (title:or OR creator:or) AND (title:collection OR creator:collection)'],
            'only words reach the search syntax')
        self.assertFalse(self.client.req('GET', '/api/store/audio?page=2')[1]['more'])
        self.pages['archive', '/advancedsearch.php'] = Response(500)
        self.assertEqual(self.client.req('GET', '/api/store/audio?page=3')[:2],
                         (502, {'error': 'The Internet Archive could not be reached. Try again in a moment.'}))

    def add_audio(self, files, ident='book', **metadata):
        self.pages['archive', f'/metadata/{ident}'] = Response.json({'metadata': metadata, 'files': files})
        return self.client.req('POST', '/api/store/audio', {'id': ident})[:2]

    def test_audio_tracks(self):
        self.start()
        status, meta = self.add_audio([
            {'name': '10-morning.mp3', 'format': 'VBR MP3', 'source': 'original', 'length': '352.67'},
            {'name': '10-morning_64kb.mp3', 'format': '64Kbps MP3', 'title': 'Morning', 'length': '05:52'},
            {'name': 'disc/2-night_64kb.MP3', 'format': '64Kbps MP3', 'length': '1:02:03'},
            {'name': '2-night_64kb.mp3', 'format': '64Kbps MP3', 'length': '1:02:03'},
            {'name': 'cover.jpg', 'format': 'JPEG'}],
            title='Белые ночи', creator='Fyodor Dostoevsky', language=['rus'])
        self.assertEqual((status, meta['title'], meta['author'], meta['language']),
                         (201, 'Белые ночи', 'Fyodor Dostoevsky', 'ru'))
        self.assertEqual(meta['tracks'], [
            {'name': '2-night_64kb.mp3', 'title': '2-night_64kb', 'duration': 3723.0},
            {'name': '10-morning_64kb.mp3', 'title': 'Morning', 'duration': 352.0},
            {'name': 'disc/2-night_64kb.MP3', 'title': '2-night_64kb', 'duration': 3723.0}],
            'the 64 kbps copies, in natural order')
        status, meta = self.add_audio([
            {'name': 'b.mp3', 'source': 'original', 'length': '1496.54'}, {'name': 'A.mp3', 'source': 'original'},
            {'name': 'c.mp3', 'source': 'derivative', 'length': 'x'}], 'originals')
        self.assertEqual((meta['title'], meta['author'], meta['language']), ('originals', '', ''))
        self.assertEqual([(t['name'], t['duration']) for t in meta['tracks']], [('A.mp3', 0), ('b.mp3', 1496.5)])
        status, meta = self.add_audio([{'name': 'c.mp3', 'source': 'derivative', 'length': 'x'}], 'any')
        self.assertEqual([(t['name'], t['duration']) for t in meta['tracks']], [('c.mp3', 0)])
        self.assertEqual(self.add_audio([{'name': 'cover.jpg'}], 'silent'),
                         (502, {'error': 'This audiobook could not be loaded from the Internet Archive.'}))

    def test_audiobooks_in_library(self):
        self.start()
        c = self.client
        self.pages['archive', '/advancedsearch.php'] = Response.json({'response': {'numFound': 1, 'docs': [
            {'identifier': 'onegin', 'title': 'Онегин', 'creator': 'Пушкин', 'language': 'rus'}]}})
        self.pages['archive', '/services/img/onegin'] = Response(200, [JPEG])

        def owned():
            return [b['owned'] for b in c.req('GET', '/api/store/audio?lang=ru')[1]['books']]
        self.assertEqual(owned(), [False])
        files = [{'name': '1.mp3', 'title': 'One', 'length': '60'}, {'name': '2.mp3', 'title': 'Two', 'length': '30'}]
        status, meta = self.add_audio(files, 'onegin', title='Онегин', creator='Пушкин', language='rus')
        self.assertEqual(status, 201)
        self.assertLess(abs(meta.pop('added') - time.time() * 1000), 5000)
        self.assertEqual(meta, {
            'id': meta['id'], 'owner': self.user['id'], 'kind': 'audio', 'source': 'archive:onegin',
            'archiveId': 'onegin', 'title': 'Онегин', 'author': 'Пушкин', 'language': 'ru', 'hasCover': True,
            'tracks': [{'name': '1.mp3', 'title': 'One', 'duration': 60.0},
                       {'name': '2.mp3', 'title': 'Two', 'duration': 30.0}]})
        status, again, _ = c.req('POST', '/api/store/audio', {'id': 'onegin'})
        self.assertEqual((status, again['id']), (200, meta['id']), 'adding twice returns the same audiobook')
        self.assertEqual(len(self.fakes.sent('archive', '/metadata/')), 1)
        self.assertEqual(owned(), [True])
        for ident in ('', '../x', 'a/b', 'x' * 101):
            self.assertEqual(c.req('POST', '/api/store/audio', {'id': ident})[:2], (400, {'error': 'invalid audiobook'}))

        book = f'/api/books/{meta["id"]}'
        self.assertEqual(c.req('GET', book + '/cover')[1], JPEG)
        self.assertEqual(c.req('GET', book + '/file')[0], 404, 'the audio is not on this server')
        patched = c.req('PATCH', book, {'track': 1, 'position': 12.5, 'fraction': 0.8})[1]
        self.assertEqual((patched['track'], patched['position'], patched['fraction']), (1, 12.5, 0.8))
        self.assertEqual(c.req('DELETE', book)[0], 204)
        self.assertEqual(c.req('GET', book)[0], 404)
        self.assertEqual(list((self.server.data / 'covers').iterdir()), [])

    def test_audiobooks_without_a_usable_cover(self):
        self.start()
        self.pages['archive', '/services/img/plain'] = Response(200, [b'<svg/>'])
        status, meta = self.add_audio([{'name': '1.mp3'}], 'plain')
        self.assertEqual((status, meta['hasCover']), (201, False))
        self.assertEqual(json.loads((self.server.data / 'library.json').read_text())[meta['id']], meta)
