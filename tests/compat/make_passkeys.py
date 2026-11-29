"""Prints made-up passkeys registered by Python's `webauthn`, with sign-ins for Rust to verify, as JSON.

Every sign-in and accepted registration is first checked against Python, so the cases record what server.py does.
The Rust tests run this each time: keys are random and never saved in the repo. By hand:
.venv/bin/python tests/compat/make_passkeys.py
"""
import datetime
import hashlib
import json
import os
import sys

import cbor2
import webauthn
from cryptography import x509
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric import ec, ed25519, padding, rsa
from cryptography.hazmat.primitives.serialization import Encoding
from cryptography.x509.oid import NameOID
from webauthn.helpers import base64url_to_bytes, bytes_to_base64url as b64
from webauthn.helpers.exceptions import WebAuthnException

RP_ID, ORIGIN = 'reader.example', 'https://reader.example'
UP, UV, BE, BS, AT = 0x01, 0x04, 0x08, 0x10, 0x40


class Device:
    """A software authenticator with one EdDSA, ES256 or RS256 key."""

    def __init__(self, alg):
        self.alg, self.cred_id = alg, os.urandom(16)
        if alg == 'EdDSA':
            self.key = ed25519.Ed25519PrivateKey.generate()
            self.cose = {1: 1, 3: -8, -1: 6, -2: self.key.public_key().public_bytes_raw()}
        elif alg == 'ES256':
            self.key = ec.generate_private_key(ec.SECP256R1())
            n = self.key.public_key().public_numbers()
            self.x, self.y = n.x.to_bytes(32, 'big'), n.y.to_bytes(32, 'big')
            self.cose = {1: 2, 3: -7, -1: 1, -2: self.x, -3: self.y}
        else:
            self.key = rsa.generate_private_key(65537, 2048)
            n = self.key.public_key().public_numbers()
            self.cose = {1: 3, 3: -257, -1: n.n.to_bytes(256, 'big'), -2: n.e.to_bytes(3, 'big')}

    def sign(self, data):
        if self.alg == 'EdDSA':
            return self.key.sign(data)
        if self.alg == 'ES256':
            return self.key.sign(data, ec.ECDSA(hashes.SHA256()))
        return self.key.sign(data, padding.PKCS1v15(), hashes.SHA256())

    def auth_data(self, flags, count, rp_id=RP_ID, attested=False):
        data = hashlib.sha256(rp_id.encode()).digest() + bytes([flags]) + count.to_bytes(4, 'big')
        if attested:
            data += bytes(16) + len(self.cred_id).to_bytes(2, 'big') + self.cred_id + cbor2.dumps(self.cose)
        return data

    def wrap(self, response):
        return {'id': b64(self.cred_id), 'rawId': b64(self.cred_id), 'type': 'public-key',
                'clientExtensionResults': {}, 'response': response}

    def create(self, challenge, flags=UP | UV, count=0, fmt='none'):
        client = client_data('webauthn.create', challenge)
        auth = self.auth_data(flags | AT, count, attested=True)
        client_hash = hashlib.sha256(client).digest()
        if fmt == 'packed':
            stmt = {'alg': self.cose[3], 'sig': self.sign(auth + client_hash)}
        elif fmt == 'fido-u2f':
            key, cert = attestation_cert()
            signed = (b'\x00' + hashlib.sha256(RP_ID.encode()).digest() + client_hash + self.cred_id
                      + b'\x04' + self.x + self.y)
            stmt = {'x5c': [cert], 'sig': key.sign(signed, ec.ECDSA(hashes.SHA256()))}
        else:
            stmt = {}
        att = cbor2.dumps({'fmt': fmt, 'attStmt': stmt, 'authData': auth})
        return self.wrap({'clientDataJSON': b64(client), 'attestationObject': b64(att)})

    def get(self, challenge, flags=UP | UV, count=1, rp_id=RP_ID, origin=ORIGIN, kind='webauthn.get', **extra):
        client, auth = client_data(kind, challenge, origin, **extra), self.auth_data(flags, count, rp_id)
        sig = self.sign(auth + hashlib.sha256(client).digest())
        return self.wrap({'clientDataJSON': b64(client), 'authenticatorData': b64(auth), 'signature': b64(sig),
                          'userHandle': b64(b'0123456789abcdef')})


def client_data(kind, challenge, origin=ORIGIN, **extra):
    return json.dumps({'type': kind, 'challenge': b64(challenge), 'origin': origin, 'crossOrigin': False, **extra}).encode()


def attestation_cert():
    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COUNTRY_NAME, 'US'),
                      x509.NameAttribute(NameOID.ORGANIZATION_NAME, 'Made Up Keys'),
                      x509.NameAttribute(NameOID.ORGANIZATIONAL_UNIT_NAME, 'Authenticator Attestation'),
                      x509.NameAttribute(NameOID.COMMON_NAME, 'Made Up Attestation')])
    start = datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc)
    cert = (x509.CertificateBuilder().subject_name(name).issuer_name(name).public_key(key.public_key())
            .serial_number(1).not_valid_before(start).not_valid_after(start + datetime.timedelta(days=36500))
            .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
            .sign(key, hashes.SHA256()))
    return key, cert.public_bytes(Encoding.DER)


def python_registers(credential, challenge):
    v = webauthn.verify_registration_response(
        credential=credential, expected_challenge=challenge, expected_rp_id=RP_ID, expected_origin=ORIGIN,
        require_user_verification=True)
    return {'id': b64(v.credential_id), 'key': b64(v.credential_public_key), 'count': v.sign_count}


def python_signs_in(credential, challenge, stored):
    return webauthn.verify_authentication_response(
        credential=credential, expected_challenge=challenge, expected_rp_id=RP_ID, expected_origin=ORIGIN,
        credential_public_key=base64url_to_bytes(stored['key']), credential_current_sign_count=stored['count'],
        require_user_verification=True).new_sign_count


def login_case(name, device, stored, accepted, credential=None, challenge=None, **options):
    challenge = challenge or os.urandom(32)
    credential = credential or device.get(challenge, **options)
    try:
        new_count = python_signs_in(credential, challenge, stored)
    except WebAuthnException:
        new_count = None
    assert (new_count is not None) == accepted, f'{name}: Python returned {new_count}'
    return {'name': name, 'stored': stored, 'challenge': b64(challenge), 'credential': credential,
            'newCount': new_count}


def main():
    logins, rejected, registrations = [], [], []
    for alg in ('EdDSA', 'ES256', 'RS256'):
        device, challenge = Device(alg), os.urandom(32)
        credential = device.create(challenge)
        stored = python_registers(credential, challenge)
        registrations.append({'name': f'none {alg}', 'challenge': b64(challenge), 'credential': credential,
                              'stored': stored})
        logins.append(login_case(alg, device, stored, True))

    for alg in ('EdDSA', 'ES256', 'RS256'):  # two verifiers in Rust, so every check runs for every key type
        synced, challenge = Device(alg), os.urandom(32)
        stored = python_registers(synced.create(challenge, flags=UP | UV | BE | BS), challenge)
        logins.append(login_case(f'synced {alg}', synced, stored, True, flags=UP | UV | BE | BS, count=0))
        for name, count, seen, ok in (('0 to 0', 0, 0, True), ('5 to 6', 5, 6, True), ('5 to 5', 5, 5, False),
                                      ('5 to 4', 5, 4, False), ('5 to 0', 5, 0, False)):
            case = login_case(f'{alg} count {name}', synced, {**stored, 'count': count}, ok, count=seen)
            (logins if ok else rejected).append(case)

        for name, options in {
            'wrong type': {'kind': 'webauthn.create'},
            'wrong origin': {'origin': 'https://evil.example'},
            'wrong port': {'origin': ORIGIN + ':8443'},
            'origin with trailing slash': {'origin': ORIGIN + '/'},
            'wrong RP ID': {'rp_id': 'evil.example'},
            'user not present': {'flags': UV},
            'user not verified': {'flags': UP},
            'backed up but not eligible': {'flags': UP | UV | BS},
            'bad token binding': {'tokenBinding': {'status': 'bogus'}},
        }.items():
            rejected.append(login_case(f'{alg} {name}', synced, stored, False, **options))
        challenge = os.urandom(32)
        rejected.append(login_case(f'{alg} wrong challenge', synced, stored, False, credential=synced.get(os.urandom(32)),
                                   challenge=challenge))
        credential = synced.get(challenge)
        signature = bytearray(base64url_to_bytes(credential['response']['signature']))
        signature[-1] ^= 1
        credential['response']['signature'] = b64(bytes(signature))
        rejected.append(login_case(f'{alg} changed signature', synced, stored, False, credential, challenge))
        rejected.append(login_case(f'{alg} different id and rawId', synced, stored, False,
                                   {**synced.get(challenge), 'rawId': b64(os.urandom(16))}, challenge))

    for fmt, alg in (('packed', 'EdDSA'), ('packed', 'ES256'), ('packed', 'RS256'), ('fido-u2f', 'ES256')):
        device, challenge = Device(alg), os.urandom(32)
        credential = device.create(challenge, fmt=fmt)
        registrations.append({'name': f'{fmt} {alg}', 'challenge': b64(challenge), 'credential': credential,
                              'stored': python_registers(credential, challenge)})

    # Only the format name matters here: Rust refuses these before looking at the statement (see the spec).
    refused = []
    for fmt in ('tpm', 'apple', 'android-key', 'android-safetynet'):
        challenge = os.urandom(32)
        refused.append({'name': fmt, 'challenge': b64(challenge), 'credential': Device('ES256').create(challenge, fmt=fmt)})

    json.dump({'rpId': RP_ID, 'origin': ORIGIN, 'logins': logins, 'rejectedLogins': rejected,
               'registrations': registrations, 'refusedFormats': refused}, sys.stdout)
    print(f'{len(logins)} sign-ins accepted and {len(rejected)} rejected by Python; '
          f'{len(registrations)} registrations, {len(refused)} refused formats', file=sys.stderr)


if __name__ == '__main__':
    main()
