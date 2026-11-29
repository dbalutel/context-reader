"""Behavior that's meant to differ from Python's (see the design), so these only run against Rust."""
import base64
import json

import cbor2

from .support import ApiTest, Client, rust_only
from .test_cli import run_command

CORRUPT = '{"ann": {"id": "1", "salt": "SECRET'


@rust_only
class CorruptDataTest(ApiTest):
    def test_corrupt_users_is_not_overwritten(self):
        server = self.fresh()
        path = server.data / 'users.json'
        path.write_text(CORRUPT)
        server.start()
        c = Client(server.base)
        for action in ('register', 'login'):
            status, body, _ = c.req('POST', f'/api/auth/{action}', {'name': 'Bob', 'password': 'secret1'})
            self.assertEqual((status, list(body)), (500, ['error']))
            self.assertNotIn('SECRET', body['error'])
            self.assertEqual(path.read_text(), CORRUPT)
        self.assertIn('users.json', server.log.read_text())
        self.assertNotIn('SECRET', server.log.read_text())
        self.assertEqual(c.req('GET', '/api/config')[0], 200, 'the server keeps running')
        path.write_text('{}')
        self.assertEqual(c.req('POST', '/api/auth/register', {'name': 'Bob', 'password': 'secret1'})[0], 200)


@rust_only
class CheckDataTest(ApiTest):
    def check(self, **files):
        server = self.fresh()
        for name, value in files.items():
            (server.data / f'{name}.json').write_text(value if isinstance(value, str) else json.dumps(value))
        before = {p.name: p.read_bytes() for p in server.data.iterdir()}
        code, output = run_command(server, 'check-data')
        self.assertEqual({p.name: p.read_bytes() for p in server.data.iterdir()}, before, 'it only reads')
        return code, output

    def user(self, *keys):
        return {'id': 'aa', 'name': 'Ann', 'salt': '5ec2e7', 'hash': '5ec2e8', 'passkeys': [
            {'id': 'c2VjcmV0', 'key': key, 'count': 1, 'name': 'iPhone', 'created': 1.5} for key in keys]}

    @staticmethod
    def key(**changes):
        # a real P-256 point: the curve's generator
        cose = {1: 2, 3: -7, -1: 1,
                -2: bytes.fromhex('6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296'),
                -3: bytes.fromhex('4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5')}
        cose.update({int(k.replace('m', '-')): v for k, v in changes.items()})
        return base64.urlsafe_b64encode(cbor2.dumps(cose)).rstrip(b'=').decode()

    def test_good_data(self):
        code, output = self.check(users={'ann': self.user(self.key(), self.key())}, sessions={'5ec2e9': {
            'user': 'aa', 'created': 1.5}}, library={'b1': {}, 'b2': {}})
        self.assertEqual(code, 0, output)
        for text in ('1 account', '2 passkeys', '1 session', '2 books'):
            self.assertIn(text, output)
        self.assertNotIn('5ec2e', output)

    def test_missing_files_are_empty(self):
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn('0 accounts', output)

    def test_corrupt_files(self):
        for name in ('users', 'sessions', 'library'):
            for text in (CORRUPT, '"SECRET"', '["SECRET"]'):
                code, output = self.check(**{name: text})
                self.assertEqual(code, 1, output)
                self.assertIn(f'{name}.json', output)
                self.assertNotIn('SECRET', output)

    def test_bad_passkeys(self):
        off_curve, ps256 = self.key(m3=bytes(32)), self.key(**{'3': -37})
        for bad in ('!!', '', off_curve, ps256, 5, None):
            code, output = self.check(users={'ann': self.user(self.key(), bad)})
            self.assertEqual(code, 1, output)
            self.assertIn('iPhone', output, 'says which passkey it is')
            self.assertIn('1 problem', output)
            for secret in ('5ec2e', 'c2VjcmV0', self.key(), off_curve, ps256):
                self.assertNotIn(secret, output)

    def test_bad_accounts(self):
        for change in ({'salt': 'xyz'}, {'hash': None}, {'id': 5}):
            code, output = self.check(users={'ann': {**self.user(), **change}})
            self.assertEqual(code, 1, output)
        self.assertEqual(self.check(users={'ann': 'not a record'})[0], 1)
