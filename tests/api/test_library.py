"""Books, uploads, covers and progress."""
import time
import urllib.parse
from concurrent.futures import ThreadPoolExecutor

from .support import AT_ONCE, ApiTest, Client, raw_request

MAX_BOOK = 100_000_000
MAX_COVER = 8 * 1024 * 1024
MAX_JSON = 64 * 1024


class LibraryTest(ApiTest):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.ann = Client(cls.base)
        cls.user = cls.ann.register('Ann')[0]

    def files(self, folder='books'):
        return {p.name for p in (self.server.data / folder).iterdir()}

    def new_book(self):
        status, meta, _ = self.ann.upload()
        self.assertEqual(status, 201)
        return meta, f'/api/books/{meta["id"]}'

    def test_book_lifecycle(self):
        c = self.ann
        before = time.time() * 1000
        meta, book = self.new_book()
        self.assertLess(abs(meta.pop('added') - before), 5000)
        book_id = meta['id']
        self.assertRegex(book_id, '^[a-f0-9]{16}$')
        self.assertEqual(meta, {'id': book_id, 'owner': self.user['id'], 'filename': 'My Book.epub',
                                'file': f'{book_id}.epub', 'size': 14, 'title': 'My Book', 'author': '', 'hasCover': False})

        status, meta, _ = c.req('PATCH', book, {
            'title': 'Real Title', 'targetLang': 'de', 'fraction': 0.5, 'hasCover': 'yes',
            'file': '../../etc/passwd', 'owner': 'someone-else'})
        self.assertEqual(status, 200)
        self.assertEqual((meta['title'], meta['targetLang'], meta['fraction']), ('Real Title', 'de', 0.5))
        self.assertFalse(meta['hasCover'], 'wrong types are ignored')
        self.assertTrue(meta['file'].startswith(book_id), 'file is not editable')
        self.assertEqual(meta['owner'], self.user['id'], 'owner is not editable')
        self.assertEqual(c.req('GET', book)[1], meta)

        status, body, headers = c.req('GET', book + '/file')
        self.assertEqual((status, body), (200, b'PK\x03\x04 fake epub'))
        self.assertEqual((headers['Content-Type'], headers['Content-Length'], headers['Cache-Control']),
                         ('application/octet-stream', '14', 'private, max-age=31536000, immutable'))
        status, body, headers = c.req('HEAD', book + '/file')
        self.assertEqual((status, body, headers['Content-Length']), (200, b'', '14'))

        self.assertEqual(c.req('GET', book + '/cover')[0], 404)
        self.assertEqual(c.req('PUT', book + '/cover', b'not an image')[0], 415)
        for data, kind in ((b'\x89PNG....', 'image/png'), (b'RIFF....WEBP', 'image/webp'), (b'\xff\xd8\xff', 'image/jpeg'),
                           (b'GIF89a', 'image/jpeg')):
            self.assertEqual(c.req('PUT', book + '/cover', data)[0], 204)
            status, body, headers = c.req('GET', book + '/cover')
            self.assertEqual((status, body, headers['Content-Type'], headers['Cache-Control']),
                             (200, data, kind, 'private, no-cache'))
        self.assertTrue(c.req('GET', book)[1]['hasCover'])

        self.assertIn(book_id, [b['id'] for b in c.req('GET', '/api/books')[1]])
        self.assertEqual(c.req('DELETE', book)[:2], (204, b''))
        self.assertEqual(c.req('GET', book + '/file')[0], 404)
        self.assertNotIn(f'{book_id}.epub', self.files())
        self.assertNotIn(book_id, self.files('covers'))

    def test_newest_first(self):
        c = Client(self.base)
        c.register('Sorter')
        a, b, d = (c.upload(f'{n}.txt', b'x')[1]['id'] for n in 'abd')
        self.assertEqual([x['id'] for x in c.req('GET', '/api/books')[1]], [d, b, a])
        c.req('PATCH', f'/api/books/{a}', {'lastOpened': time.time() * 1000 + 1e6})
        c.req('PATCH', f'/api/books/{d}', {'lastOpened': 5})
        self.assertEqual([x['id'] for x in c.req('GET', '/api/books')[1]], [a, b, d])

    def test_upload_names(self):
        self.assertEqual(self.ann.upload('virus.exe')[:2], (415, {'error': 'This file type is not supported.'}))
        self.assertEqual(self.ann.upload('')[0], 415)
        for name, filename, title, ext in (
                ('../../evil.fb2.zip', '.._.._evil.fb2.zip', '.._.._evil', '.fb2.zip'),
                ('Война и мир.EPUB', 'Война и мир.EPUB', 'Война и мир', '.epub'),
                ('a\\b.azw3', 'a_b.azw3', 'a_b', '.azw3'),
                ('v1.2 notes.html', 'v1.2 notes.html', 'v1.2 notes', '.html')):
            status, meta, _ = self.ann.upload(name)
            self.assertEqual((status, meta['filename'], meta['title'], meta['file']),
                             (201, filename, title, meta['id'] + ext))

    def test_upload_sizes(self):
        self.assertEqual(self.ann.upload('empty.epub', b'')[0], 413)
        head = (f'POST /api/books HTTP/1.1\nHost: x\nCookie: {self.ann.cookie}\nX-Filename: big.epub\n'
                f'Content-Length: {MAX_BOOK + 1}\n\n')
        status, body = raw_request(self.base, head[:-1])
        self.assertEqual(status, 413)
        self.assertIn(b'smaller than 100 MB', body)
        status, meta, _ = self.ann.upload('biggest.epub', bytes(MAX_BOOK))
        self.assertEqual((status, meta['size']), (201, MAX_BOOK))
        self.assertEqual(len(self.ann.req('GET', f'/api/books/{meta["id"]}/file')[1]), MAX_BOOK)
        self.ann.req('DELETE', f'/api/books/{meta["id"]}')

    def test_interrupted_upload_leaves_nothing(self):
        files, books = self.files(), self.server.json('library')
        head = (f'POST /api/books HTTP/1.1\nHost: x\nCookie: {self.ann.cookie}\nX-Filename: cut.epub\n'
                'Content-Length: 5000000\n')
        raw_request(self.base, head, bytes(2_000_000), half_close=True)
        deadline = time.time() + 5
        while self.files() != files and time.time() < deadline:
            time.sleep(0.05)
        self.assertEqual(self.files(), files)
        self.assertEqual(self.server.json('library'), books)

    def test_cover_and_json_sizes(self):
        _, book = self.new_book()
        png = b'\x89PNG'
        self.assertEqual(self.ann.req('PUT', book + '/cover', png + bytes(MAX_COVER - 4))[0], 204)
        for method, path, size in (('PUT', book + '/cover', MAX_COVER), ('PATCH', book, MAX_JSON)):
            status, body = raw_request(self.base, f'{method} {path} HTTP/1.1\nHost: x\nCookie: {self.ann.cookie}\n'
                                                  f'Content-Length: {size + 1}\n')
            self.assertEqual((status, body), (400, b'{"error": "too large"}') if b': ' in body
                             else (400, b'{"error":"too large"}'), path)
        fits = b'{"title":"' + b'x' * (MAX_JSON - 12) + b'"}'
        self.assertEqual(len(fits), MAX_JSON)
        status, meta, _ = self.ann.req('PATCH', book, fits)
        self.assertEqual((status, len(meta['title'])), (200, 2000))

    def test_ids_and_methods_are_validated(self):
        c = self.ann
        _, book = self.new_book()
        missing = '/api/books/0000000000000000'
        for method, path, status in (
                ('GET', '/api/books/../../server.py', 404), ('GET', '/api/books/zzzz/file', 404),
                ('GET', missing, 404), ('PATCH', missing, 404), ('GET', missing + '/file', 404),
                ('POST', book, 405), ('POST', book + '/file', 405), ('DELETE', book + '/cover', 405),
                ('GET', book + '/nope', 404), ('DELETE', '/api/books', 404)):
            self.assertEqual(c.req(method, path)[0], status, (method, path))
        self.assertEqual(Client(self.base).req('GET', '/api/books/zzzz')[0], 404, 'bad ids are refused before sign-in')
        self.assertEqual(c.req('PATCH', missing, b'not json')[0], 404, 'a missing book comes before a bad body')
        self.assertEqual(c.req('PATCH', book, b'not json')[0], 400)
        self.assertEqual(c.req('PATCH', book)[0], 200, 'an empty body changes nothing')

    def test_patch_types(self):
        _, book = self.new_book()

        def patch(**fields):
            return self.ann.req('PATCH', book, fields)[1]
        patch(fraction=0.25, track=3, hasCover=True, cfi='epubcfi(/6)', position=7)
        meta = patch(fraction=True, track=1.5, hasCover=1, cfi=5, position='9', title=['x'], lastOpened={})
        self.assertEqual((meta['fraction'], meta['track'], meta['hasCover'], meta['cfi'], meta['position'], meta['title']),
                         (0.25, 3, True, 'epubcfi(/6)', 7, 'My Book'), 'wrong types are ignored')
        self.assertNotIn('lastOpened', meta)
        meta = patch(track=True, cfi=None, position=None)
        self.assertEqual((meta['track'], meta['cfi'], meta['position']), (3, None, None), 'null clears a field')
        self.assertEqual(patch(author='я' * 2001)['author'], 'я' * 2000, 'cut by characters, not bytes')
        self.assertEqual(patch(lastOpened=1700000000000.5)['lastOpened'], 1700000000000.5)

    def test_unknown_fields_survive(self):
        meta, book = self.new_book()
        library = self.server.json('library')
        library[meta['id']]['future'] = {'nested': [1, 2.5, None, 'ж']}
        self.server.write_json('library', library)
        self.assertEqual(self.ann.req('PATCH', book, {'fraction': 1})[1]['future'], {'nested': [1, 2.5, None, 'ж']})
        self.assertEqual(self.server.json('library')[meta['id']]['future'], {'nested': [1, 2.5, None, 'ж']})

    def test_simultaneous_progress_updates_are_all_saved(self):
        library = [self.new_book()[0]['id'] for _ in range(12)]
        books = self.server.json('library')
        for book_id in library:
            books[book_id]['future'] = book_id
        self.server.write_json('library', books)

        def save(book_id):
            client = Client(self.base)
            for i in range(1, 6):
                status = client.req('PATCH', f'/api/books/{book_id}', {'fraction': i / 10},
                                    {'Cookie': self.ann.cookie})[0]
                self.assertEqual(status, 200)
        with ThreadPoolExecutor(AT_ONCE) as pool:
            list(pool.map(save, library))
        saved = self.server.json('library')
        self.assertEqual([(saved[b]['fraction'], saved[b]['future']) for b in library], [(0.5, b) for b in library])

    def test_filenames_are_percent_decoded(self):
        name = urllib.parse.quote('100% café.txt')
        status, meta, _ = self.ann.req('POST', '/api/books', b'x', {'X-Filename': name})
        self.assertEqual((status, meta['title']), (201, '100% café'))
