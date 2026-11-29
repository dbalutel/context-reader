"""Passkeys, with a software authenticator that makes real signatures."""
import base64
import hashlib
import json
import os

import cbor2
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec

from .support import ApiTest, Client


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b'=').decode()


def unb64(text):
    return base64.urlsafe_b64decode(text + '=' * (-len(text) % 4))


class SoftAuthenticator:
    """A passkey on a pretend device: makes real WebAuthn responses signed with its own P-256 key."""

    def __init__(self, rp_id, origin):
        self.key = ec.generate_private_key(ec.SECP256R1())
        self.cred_id, self.rp_id, self.origin, self.count = os.urandom(16), rp_id, origin, 0

    def _auth_data(self, attested):
        self.count += 1
        flags = 0x01 | 0x04 | (0x40 if attested else 0)  # user present, user verified, (key attached)
        data = hashlib.sha256(self.rp_id.encode()).digest() + bytes([flags]) + self.count.to_bytes(4, 'big')
        if attested:
            n = self.key.public_key().public_numbers()
            cose = cbor2.dumps({1: 2, 3: -7, -1: 1, -2: n.x.to_bytes(32, 'big'), -3: n.y.to_bytes(32, 'big')})
            data += bytes(16) + len(self.cred_id).to_bytes(2, 'big') + self.cred_id + cose
        return data

    def _client_data(self, kind, options, origin):
        return json.dumps({'type': kind, 'challenge': options['challenge'], 'origin': origin or self.origin}).encode()

    def _wrap(self, response):
        return {'id': b64(self.cred_id), 'rawId': b64(self.cred_id), 'type': 'public-key', 'response': response}

    def create(self, options, origin=None, fmt='none'):
        client = self._client_data('webauthn.create', options, origin)
        att = cbor2.dumps({'fmt': fmt, 'attStmt': {}, 'authData': self._auth_data(True)})
        return self._wrap({'clientDataJSON': b64(client), 'attestationObject': b64(att)})

    def get(self, options, origin=None):
        client, data = self._client_data('webauthn.get', options, origin), self._auth_data(False)
        sig = self.key.sign(data + hashlib.sha256(client).digest(), ec.ECDSA(hashes.SHA256()))
        return self._wrap({'clientDataJSON': b64(client), 'authenticatorData': b64(data), 'signature': b64(sig)})


class PasskeysTest(ApiTest):
    def signed_in(self, name):
        c = Client(self.base)
        c.user = c.register(name)[0]
        return c

    def add_passkey(self, c, headers=None, rp_id='127.0.0.1', origin=None):
        device = SoftAuthenticator(rp_id, origin or self.base)
        status, options, _ = c.req('POST', '/api/auth/passkey-options', headers=headers)
        self.assertEqual(status, 200)
        status, body, _ = c.req('POST', '/api/auth/passkey-add',
                                {'credential': device.create(options), 'name': 'iPhone'}, headers)
        self.assertEqual(status, 200, body)
        return device, body['user']

    def passkey_login(self, device, origin=None, headers=None):
        c = Client(self.base)
        status, options, _ = c.req('POST', '/api/auth/passkey-login-options', headers=headers)
        self.assertEqual(status, 200)
        status, body, _ = c.req('POST', '/api/auth/passkey-login', {'credential': device.get(options, origin)}, headers)
        return c, status, body, options

    def stored(self, name):
        return self.server.json('users')[name.lower()]['passkeys'][0]

    def test_options(self):
        c = self.signed_in('Olive')
        device, _ = self.add_passkey(c)
        options = c.req('POST', '/api/auth/passkey-options')[1]
        self.assertEqual(len(unb64(options.pop('challenge'))), 32)
        self.assertEqual(options, {
            'rp': {'name': 'Context Reader', 'id': '127.0.0.1'},
            'user': {'id': b64(c.user['id'].encode()), 'name': 'Olive', 'displayName': 'Olive'},
            'pubKeyCredParams': [{'type': 'public-key', 'alg': alg} for alg in (-8, -7, -257)],
            'timeout': 60000,
            # the browser is told not to add this device twice
            'excludeCredentials': [{'id': b64(device.cred_id), 'type': 'public-key'}],
            'authenticatorSelection': {'residentKey': 'required', 'requireResidentKey': True,
                                       'userVerification': 'required'},
            'attestation': 'none'})
        options = c.req('POST', '/api/auth/passkey-login-options')[1]
        self.assertEqual(len(unb64(options.pop('challenge'))), 32)
        self.assertEqual(options, {'timeout': 60000, 'rpId': '127.0.0.1', 'allowCredentials': [],
                                   'userVerification': 'required'})

    def test_passkey_sign_in(self):
        c = self.signed_in('Pia')
        device, user = self.add_passkey(c)
        self.assertEqual([(p['name'], p['id'], p['lastUsed']) for p in user['passkeys']],
                         [('iPhone', b64(device.cred_id), None)])
        self.assertNotIn('key', user['passkeys'][0], 'public keys stay on the server')
        before = self.stored('Pia')
        self.assertEqual(set(before), {'id', 'key', 'count', 'name', 'created'})

        new, status, body, _ = self.passkey_login(device)
        self.assertEqual((status, body['user']['name']), (200, 'Pia'))
        self.assertEqual(new.req('GET', '/api/auth/me')[0], 200, 'the passkey sign-in starts a session')
        after = self.stored('Pia')
        self.assertGreater(after['count'], before['count'])
        self.assertIn('lastUsed', after)

    def test_works_behind_caddy(self):
        headers = {'Host': 'reader.example', 'X-Forwarded-Proto': 'https'}
        device, _ = self.add_passkey(self.signed_in('Cad'), headers, 'reader.example', 'https://reader.example')
        self.assertEqual(self.passkey_login(device, headers=headers)[1], 200)
        self.assertEqual(self.passkey_login(device)[1], 401, 'a passkey only works at its own address')

    def test_passkey_response_cannot_be_replayed(self):
        device, _ = self.add_passkey(self.signed_in('Rex'))
        _, status, _, options = self.passkey_login(device)
        self.assertEqual(status, 200)
        replay = device.get(options)  # a fresh signature over a challenge that was already used
        status, body, _ = Client(self.base).req('POST', '/api/auth/passkey-login', {'credential': replay})
        self.assertEqual(status, 400)
        self.assertIn('expired', body['error'])

    def test_a_failed_attempt_uses_up_its_challenge(self):
        device, _ = self.add_passkey(self.signed_in('Quin'))
        _, status, _, options = self.passkey_login(device, origin='https://evil.example')
        self.assertEqual(status, 401)
        status, _, _ = Client(self.base).req('POST', '/api/auth/passkey-login', {'credential': device.get(options)})
        self.assertEqual(status, 400)

    def test_passkey_from_another_site_is_refused(self):
        device, _ = self.add_passkey(self.signed_in('Sid'))
        self.assertEqual(self.passkey_login(device, origin='https://evil.example')[1], 401)

    def test_unknown_or_removed_passkey_is_refused(self):
        _, status, body, _ = self.passkey_login(SoftAuthenticator('127.0.0.1', self.base))
        self.assertEqual(status, 401)
        self.assertIn("isn't set up here", body['error'])

        c = self.signed_in('Uma')
        device, user = self.add_passkey(c)
        status, body, _ = c.req('POST', '/api/auth/passkey-remove', {'id': user['passkeys'][0]['id']})
        self.assertEqual((status, body['user']['passkeys']), (200, []))
        self.assertEqual(self.passkey_login(device)[1], 401)

    def test_challenges_are_bound_to_their_purpose_and_account(self):
        a, b = self.signed_in('Val'), self.signed_in('Wes')
        device = SoftAuthenticator('127.0.0.1', self.base)
        options = a.req('POST', '/api/auth/passkey-options')[1]
        status, _, _ = b.req('POST', '/api/auth/passkey-add', {'credential': device.create(options)})
        self.assertEqual(status, 400, "Wes can't use the challenge issued to Val")
        options = Client(self.base).req('POST', '/api/auth/passkey-login-options')[1]
        self.assertEqual(a.req('POST', '/api/auth/passkey-add', {'credential': device.create(options)})[0], 400)

        self.assertEqual(Client(self.base).req('POST', '/api/auth/passkey-options')[0], 401, 'adding needs a session')
        self.assertEqual(a.req('POST', '/api/auth/passkey-add', {'credential': 'nope'})[0], 400)

    def test_tampered_signature_is_refused(self):
        device, _ = self.add_passkey(self.signed_in('Xia'))
        options = Client(self.base).req('POST', '/api/auth/passkey-login-options')[1]
        cred = device.get(options)
        sig = bytearray(unb64(cred['response']['signature']))
        sig[-1] ^= 1
        cred['response']['signature'] = b64(bytes(sig))
        self.assertEqual(Client(self.base).req('POST', '/api/auth/passkey-login', {'credential': cred})[0], 401)

    def test_a_passkey_is_added_only_once(self):
        a, b = self.signed_in('Yan'), self.signed_in('Zed')
        device, _ = self.add_passkey(a)
        options = b.req('POST', '/api/auth/passkey-options')[1]
        status, body, _ = b.req('POST', '/api/auth/passkey-add', {'credential': device.create(options)})
        self.assertEqual((status, body), (409, {'error': 'This passkey is already set up.'}))

    def test_bad_attestation_is_refused(self):
        c = self.signed_in('Abe')
        for fmt in ('packed', 'made-up'):  # 'packed' needs a signature
            options = c.req('POST', '/api/auth/passkey-options')[1]
            cred = SoftAuthenticator('127.0.0.1', self.base).create(options, fmt=fmt)
            status, body, _ = c.req('POST', '/api/auth/passkey-add', {'credential': cred})
            self.assertEqual((status, body), (400, {'error': "That passkey couldn't be added. Try again."}), fmt)

    def test_failed_passkeys_count_toward_throttling(self):
        headers = {'X-Real-IP': '203.0.113.50'}
        c = Client(self.base)
        for _ in range(10):
            device = SoftAuthenticator('127.0.0.1', self.base)
            self.assertEqual(self.passkey_login(device, headers=headers)[1], 401)
        self.assertEqual(self.passkey_login(device, headers=headers)[1], 429)
        status, _, _ = c.req('POST', '/api/auth/login', {'name': 'x', 'password': 'y'}, headers)
        self.assertEqual(status, 429, 'passwords and passkeys share the limit')
