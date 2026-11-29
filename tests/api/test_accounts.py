"""Sign-up, sign-in, sessions, throttling and keeping each account's library private."""
import hashlib
import json
import time
from concurrent.futures import ThreadPoolExecutor

from .support import AT_ONCE, ApiTest, Client

OLD_BOOK = {'id': '0123456789abcdef', 'filename': 'old.epub', 'file': 'old.epub', 'size': 1, 'added': 1,
            'title': 'Old', 'author': '', 'hasCover': False}


class AccountsTest(ApiTest):
    @classmethod
    def prepare(cls, server):
        # a book uploaded before accounts existed: the first account adopts it
        server.write_json('library', {OLD_BOOK['id']: OLD_BOOK})

    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        cls.ann = Client(cls.base)
        cls.ann_user, cls.ann_headers = cls.ann.register('Ann')

    def login(self, name, password='secret1', headers=None, client=None):
        return (client or Client(self.base)).req('POST', '/api/auth/login', {'name': name, 'password': password}, headers)

    def test_accounts(self):
        cookie = self.ann_headers['Set-Cookie']
        for part in ('cr_session=', 'Path=/', 'HttpOnly', 'SameSite=Lax', 'Max-Age=31536000'):
            self.assertIn(part, cookie)
        self.assertNotIn('Secure', cookie)
        anon = Client(self.base)
        self.assertEqual(anon.req('GET', '/api/books')[0], 401)
        self.assertEqual(anon.req('POST', '/api/lookup', {'text': 'x', 'target': 'de'})[0], 401)
        self.assertEqual(anon.req('GET', '/api/auth/me')[:2], (401, {'error': 'Sign in to continue.'}))
        self.assertEqual(anon.req('GET', '/api/config')[:2],
                         (200, {'ai': True, 'targets': ['en', 'ru', 'ro', 'de'], 'signups': True, 'passkeys': True}))

        def register(name, password):
            return anon.req('POST', '/api/auth/register', {'name': name, 'password': password})[0]
        self.assertEqual(register('ann', 'whatever1'), 409)
        self.assertEqual(register('<script>', 'whatever1'), 400)
        self.assertEqual(register('Bob', '123'), 400)
        self.assertEqual(self.login('Ann', 'wrong')[0], 401)

        status, body, _ = self.login('ANN', client=anon)
        self.assertEqual((status, body['user']), (200, {'id': self.ann_user['id'], 'name': 'Ann', 'passkeys': []}))
        self.assertEqual(anon.req('GET', '/api/auth/me')[1]['user']['name'], 'Ann')
        status, body, headers = anon.req('POST', '/api/auth/logout')
        self.assertEqual((status, body), (204, b''))
        self.assertIn('Max-Age=0', headers['Set-Cookie'])
        self.assertEqual(anon.req('GET', '/api/auth/me')[0], 401)

    def test_only_hashes_are_stored(self):
        stored = json.dumps(self.server.json('users')) + json.dumps(self.server.json('sessions'))
        self.assertNotIn('secret1', stored)
        token = self.ann.cookie.split('=', 1)[1]
        self.assertNotIn(token, stored)
        self.assertIn(hashlib.sha256(token.encode()).hexdigest(), self.server.json('sessions'))
        user = self.server.json('users')['ann']
        expected = hashlib.scrypt(b'secret1', salt=bytes.fromhex(user['salt']), n=2 ** 14, r=8, p=1, dklen=32)
        self.assertEqual(user['hash'], expected.hex())

    def test_cookie_is_secure_over_https(self):
        _, _, headers = self.login('Ann', headers={'X-Forwarded-Proto': 'https'})
        self.assertIn('; Secure', headers['Set-Cookie'])

    def test_libraries_are_private(self):
        books = self.ann.req('GET', '/api/books')[1]
        self.assertIn(OLD_BOOK['id'], [b['id'] for b in books], 'first account adopts existing books')
        self.assertEqual(self.server.json('library')[OLD_BOOK['id']]['owner'], self.ann_user['id'])
        _, meta, _ = self.ann.upload('Ann only.txt', b'hello')

        bob = Client(self.base)
        bob.register('Bob', 'secret2')
        self.assertEqual(bob.req('GET', '/api/books')[1], [])
        path = f'/api/books/{meta["id"]}'
        for method, target in (('GET', path), ('GET', path + '/file'), ('PATCH', path), ('DELETE', path),
                               ('GET', path + '/cover'), ('PUT', path + '/cover')):
            body = {} if method == 'PATCH' else b'\x89PNG' if method == 'PUT' else None
            self.assertEqual(bob.req(method, target, body)[0], 404, (method, target))
        self.assertEqual(self.ann.req('GET', path + '/file')[1], b'hello')

    def test_closed_signups(self):
        server = self.fresh({'READER_SIGNUPS': 'closed'}).start()
        c = Client(server.base)
        self.assertFalse(c.req('GET', '/api/config')[1]['signups'])
        status, body, _ = c.req('POST', '/api/auth/register', {'name': 'Mallory', 'password': 'secret1'})
        self.assertEqual(status, 403)
        self.assertIn('Ask the person', body['error'])
        self.assertEqual(server.json('users'), {})

    def test_failed_sign_ins_are_throttled_per_ip(self):
        server = self.fresh().start()
        c = Client(server.base)
        c.register('Tess')
        started = time.time()
        for _ in range(10):
            self.assertEqual(self.login('Tess', 'wrong', client=c)[0], 401)
        self.assertGreater(time.time() - started, 5, 'each wrong password waits half a second')
        self.assertEqual(self.login('Tess', client=c)[0], 429, 'even the right password waits once an IP is throttled')
        # Caddy's X-Forwarded-For (last entry) is the client address, so another client is not affected
        self.assertEqual(self.login('Tess', client=c, headers={'X-Forwarded-For': '127.0.0.1, 203.0.113.7'})[0], 200)
        self.assertEqual(self.login('Tess', client=c, headers={'X-Forwarded-For': '203.0.113.7, 127.0.0.1'})[0], 429)
        # behind Cloudflare, Caddy passes the visitor as X-Real-IP
        self.assertEqual(self.login('Tess', client=c, headers={
            'X-Real-IP': '198.51.100.9', 'X-Forwarded-For': '127.0.0.1'})[0], 200)

    def test_waiting_after_a_wrong_password_does_not_block_others(self):
        server = self.fresh().start()
        Client(server.base).register('Tess')
        with ThreadPoolExecutor(AT_ONCE) as pool:
            started = time.time()
            wrong = [pool.submit(self.login, 'Tess', 'wrong', None, Client(server.base)) for _ in range(AT_ONCE)]
            time.sleep(0.1)
            self.assertEqual(Client(server.base).req('GET', '/api/config')[0], 200)
            self.assertLess(time.time() - started, 0.45)
            self.assertEqual({f.result()[0] for f in wrong}, {401})

    def test_names(self):
        def register(name):
            return Client(self.base).req('POST', '/api/auth/register', {'name': name, 'password': 'secret1'})[0]
        self.assertEqual(register('Straße'), 200)
        self.assertEqual(register('STRASSE'), 409, 'names are compared after full case folding')
        self.assertIn('strasse', self.server.json('users'))
        self.assertEqual(self.login('strasse')[1]['user']['name'], 'Straße')
        self.assertEqual(register('  Ольга Б. '), 200)
        self.assertEqual(self.login('ОЛЬГА Б.')[1]['user']['name'], 'Ольга Б.')
        self.assertEqual(register('Zoë'), 200)
        for bad in ('', ' ', '-dash', 'a' * 33, 'tab\there', 'éclair', 'a/b', '👻'):
            self.assertEqual(register(bad), 400, repr(bad))
        self.assertEqual(register('я' * 32), 200, 'the limit counts characters, not bytes')

    def test_sessions_expire_after_a_year(self):
        server, now = self.fresh(), time.time() * 1000
        user = {'id': 'aaaaaaaaaaaaaaaa', 'name': 'Old', 'created': 1, 'salt': '00', 'hash': '00'}
        year = 365 * 86400e3
        server.write_json('users', {'old': user})
        server.write_json('sessions', {hashlib.sha256(token.encode()).hexdigest(): {'user': user['id'], 'created': created}
                                       for token, created in (('fresh', now - year + 60e3), ('stale', now - year - 60e3),
                                                              ('whole', int(now)))})
        server.start()
        for token, status in (('fresh', 200), ('whole', 200), ('stale', 401), ('unknown', 401)):
            got = Client(server.base).req('GET', '/api/auth/me', headers={'Cookie': f'other=1; cr_session={token}'})[0]
            self.assertEqual(got, status, token)

    def test_unknown_fields_survive(self):
        server = self.fresh()
        Client(server.start().base).register('Uma')
        users, sessions = server.json('users'), server.json('sessions')
        users['uma'].update(future={'nested': [1, 2.5, None, 'ж']}, created=1700000000000.125)
        next(iter(sessions.values()))['device'] = {'kind': 'phone'}
        server.write_json('users', users)
        server.write_json('sessions', sessions)
        Client(server.base).register('Vic')
        self.assertEqual(self.login('Uma', client=Client(server.base))[0], 200, 'no restart is needed')
        self.assertEqual(server.json('users')['uma'], users['uma'])
        for key, session in sessions.items():
            self.assertEqual(server.json('sessions')[key], session)

    def test_simultaneous_sign_ups_are_all_saved(self):
        server = self.fresh().start()
        names = [f'User {i}' for i in range(12)]
        with ThreadPoolExecutor(AT_ONCE) as pool:
            list(pool.map(lambda name: Client(server.base).register(name), names))
        self.assertEqual({u['name'] for u in server.json('users').values()}, set(names))
        self.assertEqual(len(server.json('sessions')), 12)

    def test_routes_that_do_not_exist(self):
        for method, path, status in (('GET', '/api/auth/login', 404), ('POST', '/api/auth/nope', 404),
                                     ('PUT', '/api/auth/me', 401), ('GET', '/api/nope', 401)):
            self.assertEqual(Client(self.base).req(method, path)[0], status, (method, path))
        self.assertEqual(self.ann.req('GET', '/api/nope')[:2], (404, {'error': 'not found'}))

    def test_bad_json(self):
        for body in (b'not json', b'[1]', b'"text"'):
            status, reply, _ = Client(self.base).req('POST', '/api/auth/login', body)
            self.assertEqual((status, list(reply)), (400, ['error']), body)
