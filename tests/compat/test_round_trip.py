"""Switching servers on the same data: Python, then Rust, then back to Python, then Rust again. Nothing may be lost.

.venv/bin/python -m unittest tests.compat.test_round_trip   (needs `cargo build` first)
ROLLBACK_VERSIONS="abc123 def456" tries other commits' server.py; a path to a server.py file works too.
"""
import base64
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

from tests.api.support import ROOT, Client, ServerProcess
from tests.api.test_cli import run_command

from .make_passkeys import BE, BS, RP_ID, UP, UV, Device, b64

# the baseline, and the version that was live on 2026-11-29 (judging by the public site)
VERSIONS = os.environ.get('ROLLBACK_VERSIONS', '992b7a0 c5c0d83').split()
BEHIND_CADDY = {'Host': RP_ID, 'X-Forwarded-Proto': 'https'}
SYNCED = UP | UV | BE | BS
EXACT_TIME = 1700000000000.1235
AUDIOBOOK = {
    'id': 'aaaaaaaaaaaaaaaa', 'kind': 'audio', 'source': 'archive:onegin', 'archiveId': 'onegin', 'added': EXACT_TIME,
    'tracks': [{'name': '1.mp3', 'title': 'Глава 1', 'duration': 60.0}, {'name': '2.mp3', 'title': 'Two', 'duration': 0}],
    'hasCover': False, 'title': 'Онегин', 'author': 'Пушкин', 'language': 'ru', 'future': {'nested': [1, 2.5, None, 'ж']}}
OLD_BOOK = {'id': 'bbbbbbbbbbbbbbbb', 'filename': 'old.txt', 'file': 'old.txt', 'size': 3, 'added': 1, 'title': 'Old',
            'author': '', 'hasCover': False}


def server_script(version, folder):
    if Path(version).is_file():
        return Path(version).resolve()
    archive = subprocess.run(['git', 'archive', version, 'server.py'], cwd=ROOT, check=True, capture_output=True).stdout
    subprocess.run(['tar', '-x', '-C', folder], input=archive, check=True)
    return Path(folder, 'server.py')


class Passkey:
    """A made-up device, and how often it has signed in."""

    def __init__(self, alg, flags=UP | UV, counts=True):
        self.device, self.flags, self.counts, self.count = Device(alg), flags, counts, 0

    def add(self, client):
        options = client.req('POST', '/api/auth/passkey-options', headers=BEHIND_CADDY)[1]
        credential = self.device.create(decode(options['challenge']), flags=self.flags)
        return client.req('POST', '/api/auth/passkey-add', {'credential': credential, 'name': 'Phone'}, BEHIND_CADDY)

    def sign_in(self, base, replay=False):
        if self.counts and not replay:
            self.count += 1
        client = Client(base)
        options = client.req('POST', '/api/auth/passkey-login-options', headers=BEHIND_CADDY)[1]
        credential = self.device.get(decode(options['challenge']), flags=self.flags, count=self.count)
        return client.req('POST', '/api/auth/passkey-login', {'credential': credential},
                          {**BEHIND_CADDY, 'X-Real-IP': b64(os.urandom(6))})[:2]


def decode(text):
    return base64.urlsafe_b64decode(text + '=' * (-len(text) % 4))


class RoundTripTest(unittest.TestCase):
    def test_python_rust_python(self):
        for version in VERSIONS:
            with self.subTest(version), tempfile.TemporaryDirectory() as code, tempfile.TemporaryDirectory() as data:
                self.data = Path(data)
                self.script = server_script(version, code)
                self.passwords, self.passkeys, self.sessions, self.books = {}, {}, {}, {}
                with self.running('python') as server:
                    self.first_use(server)
                    self.add_more(server, 'Python')
                for kind in ('rust', 'python', 'rust'):
                    with self.running(kind) as server:
                        self.check_everything(server)
                        self.add_more(server, f'{kind} {len(self.passwords)}')
                        self.check_everything(server)

    def running(self, kind):
        server = ServerProcess(kind=kind, data=self.data, script=self.script)
        test = self

        class Running:
            def __enter__(self):
                if kind == 'rust':
                    code, output = run_command(server, 'check-data')
                    test.assertEqual(code, 0, output)
                return server.start()

            def __exit__(self, *_):
                server.close()
        return Running()

    def first_use(self, server):
        server.write_json('library', {OLD_BOOK['id']: OLD_BOOK})
        (self.data / 'books/old.txt').write_bytes(b'old')
        self.account(server, 'Straße')
        owner = server.json('users')['strasse']['id']
        self.assertEqual(server.json('library')[OLD_BOOK['id']]['owner'], owner, 'the first account adopts old books')

        # fields from some future version, and a number that careless JSON handling would change
        users, library = server.json('users'), server.json('library')
        users['strasse'].update(future=['kept'], created=EXACT_TIME)
        library[AUDIOBOOK['id']] = {**AUDIOBOOK, 'owner': owner}
        server.write_json('users', users)
        server.write_json('library', library)
        self.owner = owner
        self.books[OLD_BOOK['id']] = ('Straße', b'old', {'owner': owner, **OLD_BOOK}, None)
        self.books[AUDIOBOOK['id']] = ('Straße', None, {**AUDIOBOOK, 'owner': owner}, None)

    def account(self, server, name):
        client = Client(server.base)
        client.register(name, f'пароль {name}')
        self.passwords[name] = f'пароль {name}'
        self.sessions[name] = client.cookie
        return client

    def as_user(self, server, name, method, path, body=None, **headers):
        return Client(server.base).req(method, path, body, {'Cookie': self.sessions[name], **headers})

    def add_more(self, server, label):
        """Add one of everything, and change what was already there."""
        name = f'Я {label}'
        client = self.account(server, name)
        for alg, flags, counts in (('EdDSA', UP | UV, True), ('ES256', UP | UV, True), ('RS256', UP | UV, True),
                                   ('ES256', SYNCED, False)):
            passkey = Passkey(alg, flags, counts)
            status, body, _ = passkey.add(client)
            self.assertEqual(status, 200, body)
            self.passkeys[f'{name} {alg} {flags}'] = (name, passkey)

        contents, cover = f'book by {label}'.encode(), b'\x89PNG ' + label.encode()
        status, meta, _ = client.upload(f'Книга {label}.fb2.zip', contents)
        self.assertEqual(status, 201)
        path = f'/api/books/{meta["id"]}'
        self.assertEqual(client.req('PUT', path + '/cover', cover)[0], 204)
        changes = {'title': f'Название {label}', 'cfi': 'epubcfi(/6/4)', 'fraction': 1 / 3, 'lastOpened': EXACT_TIME}
        meta = client.req('PATCH', path, changes)[1]
        self.books[meta['id']] = (name, contents, meta, cover)

        doomed = client.upload('doomed.txt', b'x')[1]
        self.assertEqual(client.req('DELETE', f'/api/books/{doomed["id"]}')[0], 204)

        progress = {'track': len(self.passwords), 'position': len(self.passwords) + 0.1, 'fraction': 0.7}
        for book_id in (AUDIOBOOK['id'], OLD_BOOK['id']):
            owner, contents, expected, cover = self.books[book_id]
            status, changed, _ = self.as_user(server, owner, 'PATCH', f'/api/books/{book_id}', progress)
            self.assertEqual((status, changed), (200, {**expected, **progress}))
            self.books[book_id] = (owner, contents, changed, cover)

    def check_everything(self, server):
        for name, cookie in self.sessions.items():
            status, body, _ = Client(server.base).req('GET', '/api/auth/me', headers={'Cookie': cookie})
            self.assertEqual((status, body.get('user', {}).get('name')), (200, name), 'sessions still work')
        for name, password in self.passwords.items():
            for typed in (name, name.upper(), name.casefold()):
                status, body, _ = Client(server.base).req('POST', '/api/auth/login', {'name': typed, 'password': password})
                self.assertEqual((status, body.get('user', {}).get('name')), (200, name), typed)
        wrong = Client(server.base).req('POST', '/api/auth/login', {'name': 'Straße', 'password': 'wrong'})
        self.assertEqual(wrong[0], 401)

        for label, (name, passkey) in self.passkeys.items():
            status, body = passkey.sign_in(server.base)
            self.assertEqual((status, body.get('user', {}).get('name')), (200, name), label)
            if passkey.counts:
                self.assertEqual(passkey.sign_in(server.base, replay=True)[0], 401, f'{label}: an old count is refused')

        for name in self.passwords:
            mine = {book_id for book_id, (owner, *_) in self.books.items() if owner == name}
            self.assertEqual({b['id'] for b in self.as_user(server, name, 'GET', '/api/books')[1]}, mine)
        for book_id, (name, contents, meta, cover) in self.books.items():
            path = f'/api/books/{book_id}'
            self.assertEqual(self.as_user(server, name, 'GET', path)[1], meta)
            self.assertEqual(server.json('library')[book_id], meta)
            status, body, _ = self.as_user(server, name, 'GET', path + '/file')
            self.assertEqual((status, body) if contents else status, (200, contents) if contents else 404)
            status, body, _ = self.as_user(server, name, 'GET', path + '/cover')
            self.assertEqual((status, body) if cover else status, (200, cover) if cover else 404)
        self.assertEqual(set(server.json('library')), set(self.books))

        first = server.json('users')['strasse']
        self.assertEqual((first['future'], first['created'], first['id']), (['kept'], EXACT_TIME, self.owner))
        files = {p.name for p in (self.data / 'books').iterdir()}
        self.assertEqual(files, {meta['file'] for *_, meta, _ in self.books.values() if 'file' in meta},
                         'no leftover files')


if __name__ == '__main__':
    unittest.main()
