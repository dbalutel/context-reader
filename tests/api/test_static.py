"""The frontend's files: types, caching, security headers and staying inside the public folder."""
import os
import tempfile
from pathlib import Path

from .support import ROOT, ApiTest, Client, raw_request


class StaticTest(ApiTest):
    def get(self, path, method='GET', **headers):
        return Client(self.base).req(method, path, headers={k.replace('_', '-'): v for k, v in headers.items()})

    def test_pages_and_headers(self):
        index = (ROOT / 'public/index.html').read_bytes()
        for path in ('/', '/index.html', '/?from=home'):
            status, body, headers = self.get(path)
            self.assertEqual((status, body), (200, index), path)
            csp = headers['Content-Security-Policy']
            for rule in ("default-src 'self'", "script-src 'self' 'wasm-unsafe-eval'", "frame-ancestors 'self'",
                         "media-src 'self' blob: data: https://archive.org https://*.archive.org", "object-src 'none'"):
                self.assertIn(rule, csp)
            self.assertEqual((headers['Content-Type'], headers['X-Content-Type-Options'], headers['Referrer-Policy'],
                              headers['Cache-Control']),
                             ('text/html; charset=utf-8', 'nosniff', 'no-referrer', 'private, no-cache'))
        for path, kind, cache in (
                ('/app.js', 'text/javascript; charset=utf-8', 'private, no-cache'),
                ('/app.css', 'text/css; charset=utf-8', 'private, no-cache'),
                ('/manifest.webmanifest', 'application/manifest+json', 'private, no-cache'),
                ('/icons/icon.svg', 'image/svg+xml', 'private, no-cache'),
                ('/screenshots/library.jpg', 'image/jpeg', 'private, no-cache'),
                ('/fonts/fonts.css', 'text/css; charset=utf-8', 'public, max-age=604800'),
                ('/fonts/Literata-normal-latin.woff2', 'font/woff2', 'public, max-age=604800'),
                ('/vendor/foliate/VERSION', 'application/octet-stream', 'public, max-age=604800'),
                ('/vendor/foliate/vendor/pdfjs/cmaps/78-H.bcmap', 'application/octet-stream', 'public, max-age=604800')):
            status, body, headers = self.get(path)
            self.assertEqual((status, body), (200, (ROOT / 'public' / path[1:]).read_bytes()), path)
            self.assertEqual((headers['Content-Type'], headers['Cache-Control']), (kind, cache), path)
            self.assertNotIn('Content-Security-Policy', headers)
        self.assertEqual(self.get('/sw.js')[2]['Service-Worker-Allowed'], '/')

    def test_head_etag_and_304(self):
        status, body, headers = self.get('/app.js', 'HEAD')
        size = str((ROOT / 'public/app.js').stat().st_size)
        self.assertEqual((status, body, headers['Content-Length']), (200, b'', size))
        status, body, again = self.get('/app.js', If_None_Match=headers['ETag'])
        self.assertEqual((status, body, again['ETag'], again['Cache-Control']),
                         (304, b'', headers['ETag'], 'private, no-cache'))
        self.assertEqual(self.get('/app.js', If_None_Match='"old"')[0], 200)
        self.assertIn('Content-Security-Policy', self.get('/', If_None_Match=self.get('/')[2]['ETag'])[2])

    def test_missing_files_and_methods(self):
        self.assertEqual(self.get('/nope.js')[:2], (404, {'error': 'not found'}))
        self.assertEqual(self.get('/fonts')[0], 404, 'folders are not listed')
        self.assertEqual(self.get('/', 'POST')[:2], (405, {'error': 'method not allowed'}))

    def test_files_outside_public_stay_private(self):
        with tempfile.TemporaryDirectory() as tmp:
            public, secret = Path(tmp, 'public'), Path(tmp, 'secret.txt')
            (public / 'sub').mkdir(parents=True)
            (public / 'sub/ok name.txt').write_text('fine')
            (public / 'index.html').write_text('home')
            secret.write_text('secret')
            Path(tmp, 'public-other').mkdir()
            Path(tmp, 'public-other/x.txt').write_text('secret')
            os.symlink(secret, public / 'link.txt')
            os.symlink(tmp, public / 'linked')
            os.symlink(public / 'sub/ok name.txt', public / 'inside.txt')
            server = self.fresh(public=public).start()
            for path in ('/../secret.txt', '/%2e%2e/secret.txt', '/sub/../../secret.txt', '/..%2fsecret.txt',
                         '/%2e%2e%2fpublic-other/x.txt', '/link.txt', '/linked/secret.txt', f'/{secret}', f'/%2f{secret}'):
                status, body = raw_request(server.base, f'GET {path} HTTP/1.1\nHost: x\n')
                self.assertEqual(status, 404, path)
                self.assertNotIn(b'secret', body)
            for path in ('/sub/ok%20name.txt', '/inside.txt', '/sub/../sub/ok%20name.txt'):
                status, body = raw_request(server.base, f'GET {path} HTTP/1.1\nHost: x\n')
                self.assertEqual((status, body), (200, b'fine'), path)
            (public / 'index.html').write_text('home, changed')
            self.assertEqual(Client(server.base).req('GET', '/')[1], b'home, changed')
